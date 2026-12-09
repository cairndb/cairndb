import assert from "node:assert/strict";
import { test } from "node:test";
import { VERSION } from "./index.ts";

test("VERSION has three parts", () => {
  assert.equal(VERSION.split(".").length, 3);
});
