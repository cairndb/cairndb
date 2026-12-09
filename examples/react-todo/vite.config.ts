import { defineConfig } from "vite";

export default defineConfig({
  // The database runs in a module Worker.
  worker: { format: "es" },
  // One copy of React, also for the workspace's `@cairndb/react`.
  resolve: { dedupe: ["react", "react-dom"] },
});
