/** The database's Worker, in which each write takes `?ms=` milliseconds longer. */
import "/bindings/js/dist/worker.js";
import { Db } from "/bindings/js/dist/wasm/cairndb_wasm.js";

const ms = Number(new URL(import.meta.url).searchParams.get("ms"));
const write = Db.prototype.write;
Db.prototype.write = function (...args) {
  const end = performance.now() + ms;
  while (performance.now() < end);
  return write.apply(this, args);
};
