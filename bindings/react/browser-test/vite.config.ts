/**
 * Builds the browser test page (`index.html`, `main.tsx`) into `build/`, bundling React, the
 * hooks and the `cairndb` package as an app's bundler would.
 */
import { fileURLToPath } from "node:url";
import { defineConfig } from "vite";

export default defineConfig({
  // React in development mode: it has `act`, which React Testing Library needs, and its checks.
  mode: "development",
  define: { "process.env.NODE_ENV": JSON.stringify("development") },
  root: fileURLToPath(new URL(".", import.meta.url)),
  // Development React and the test tools make one large file, which is fine for tests.
  build: { outDir: "build", emptyOutDir: true, chunkSizeWarningLimit: 2000 },
  // The database runs in a module Worker.
  worker: { format: "es" },
  resolve: { dedupe: ["react", "react-dom"] },
  preview: { port: 4174, strictPort: true },
});
