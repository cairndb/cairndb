// Samples of the page "Web" (docs/platforms/web.md). Type-checked by the site's build.

// #region vite
// vite.config.ts
import { defineConfig } from "vite";

export default defineConfig({
  // the database runs in a module Worker
  worker: { format: "es" },
});
// #endregion vite
