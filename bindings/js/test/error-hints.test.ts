/** Error hints and docs anchors, and the errors page that lists them. */
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { describe, test } from "node:test";
import { hints } from "../src/error-kinds.ts";
import { toError } from "../src/errors.ts";
import * as api from "../src/node.ts";
import { CairnDBError, createDatabase, type ErrorCode, InvalidValueError } from "../src/node.ts";
import { importGlue } from "../src/wasm.ts";
import { shop } from "./shop.ts";
import { wasmMissing } from "./wasm-available.ts";

const skip = wasmMissing();

describe("errors", { skip }, () => {
  test("every error carries the core's hint and docs anchor", async () => {
    const db = await createDatabase({ name: "hints", collections: shop });
    const glue = await importGlue();
    const kinds = glue.errorKinds();
    // `src/error-kinds.ts` is written from the core when the wasm file is built.
    assert.deepEqual(
      Object.entries(hints),
      kinds.map(({ code, hint }) => [code, hint]),
      "src/error-kinds.ts is out of date: build the wasm file again",
    );
    for (const { code, hint, docsAnchor } of kinds) {
      const error = new CairnDBError(code as ErrorCode, "x");
      assert.equal(error.hint, hint, code);
      assert.equal(error.docsAnchor, docsAnchor, code);
    }
    const thrown = await db.collections.products
      .insert({ id: "x", name: "x", price: "free" } as never)
      .catch((e) => e);
    assert.ok(thrown instanceof InvalidValueError);
    assert.equal(thrown.docsAnchor, "errors#invalid-value");
    assert.ok(thrown.hint.length > 0);
    await db.close();
  });

  test("the errors page has a section for every error, with its name, class and hint", async () => {
    const page = readFileSync(new URL("../../../site/errors.md", import.meta.url), "utf8");
    // Each `### ` heading and its text, keyed by the anchor a Markdown renderer gives it.
    const sections = new Map<string, string>();
    for (const part of page.split(/^### /m).slice(1)) {
      const [heading = "", ...body] = part.split("\n");
      sections.set(heading.trim().toLowerCase().replace(/ /g, "-"), body.join("\n"));
    }
    // Opening a database loads the wasm module, which `errorKinds` needs.
    await (await createDatabase({ name: "page", collections: shop })).close();
    const kinds = (await importGlue()).errorKinds();
    assert.equal(sections.size, kinds.length);
    for (const { code, hint, docsAnchor } of kinds) {
      const section = sections.get(docsAnchor.replace("errors#", ""));
      assert.ok(section, `no section for ${docsAnchor}`);
      // The class the package throws for this code, by the name the package exports it under.
      const thrown = toError({ code, message: "x" });
      assert.equal(thrown.code, code, `no class for ${code}`);
      const exported = Object.entries(api).find(([, value]) => value === thrown.constructor);
      assert.ok(exported, `the class for ${code} is not exported`);
      assert.ok(section.startsWith(`\n\`${code}\` (\`${exported[0]}\`)`), `${code} ${exported[0]}`);
      assert.ok(section.includes(`**Fix:** ${hint}`), code);
    }
  });
});
