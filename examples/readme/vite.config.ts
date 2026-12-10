/** Builds the page that runs the README's quickstart and React example in browsers. */
import { defineConfig } from "vite";

export default defineConfig({
  // The database runs in a module Worker.
  worker: { format: "es" },
  resolve: { dedupe: ["react", "react-dom"] },
  preview: { port: 4176, strictPort: true },
});
