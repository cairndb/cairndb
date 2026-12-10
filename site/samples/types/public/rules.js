// Samples of the page "Web" (docs/platforms/web.md): a module of custom merge rules, served as
// it is (in a Vite app, from the `public` folder). Type-checked by the site's build.

// #region module
// public/rules.js: loaded by the database's Worker
/** @param {import("cairndb").RuleInput} input */
const highest = ({ versions }) => {
  const prices = versions.map((v) => v.value).filter((v) => typeof v === "number");
  return prices.length > 0 ? Math.max(...prices) : null; // null: no value
};

export const rules = { highest };
// #endregion module
