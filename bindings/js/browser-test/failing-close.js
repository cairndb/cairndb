/** The database's Worker, in which closing the database fails once it has closed. */
import "/bindings/js/dist/worker.js";
import { Db } from "/bindings/js/dist/wasm/cairndb_wasm.js";

const close = Db.prototype.close;
Db.prototype.close = function () {
  close.call(this);
  throw new Error("closing failed");
};
