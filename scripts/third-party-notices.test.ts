/**
 * Tests of the pure parts of third-party-notices.ts.
 *
 * Run: node --test scripts/third-party-notices.test.ts
 */
import assert from "node:assert/strict";
import { test } from "node:test";
import {
  isLicenseFile,
  leadingComment,
  normalized,
  render,
  treeCrates,
  uncoveredTerms,
} from "./third-party-notices.ts";

test("cargo tree lines give each crate once", () => {
  const output = [
    "cairndb-wasm v0.1.0 (D:\\repo\\crates\\cairndb-wasm)",
    "aead v0.6.1",
    "aead v0.6.1 (*)",
    "cairndb-core v0.1.0 (/repo/crates/cairndb-core) (*)",
    "zeroize v1.8.2",
    "foo v0.1.0 (https://github.com/x/foo#abc123)",
    "",
  ].join("\r\n");
  assert.deepEqual(treeCrates(output), [
    { name: "cairndb-wasm", version: "0.1.0" },
    { name: "aead", version: "0.6.1" },
    { name: "cairndb-core", version: "0.1.0" },
    { name: "zeroize", version: "1.8.2" },
    { name: "foo", version: "0.1.0" },
  ]);
});

test("licence files are recognised by their names", () => {
  for (const name of ["LICENSE", "LICENSE-MIT", "license.txt", "LICENCE", "COPYING", "NOTICE"]) {
    assert.ok(isLicenseFile(name), name);
  }
  for (const name of ["README.md", "Cargo.toml", "licensed.rs", "src"]) {
    assert.ok(!isLicenseFile(name), name);
  }
});

test("texts are the same on every system", () => {
  assert.equal(normalized("\r\n a  \r\nb\t\r\n\r\n"), "a\nb\n");
});

test("a C file's first comment is its notice", () => {
  const source = "/* Copyright (C) 2011 by Someone\n *\n * Permission granted.\n */\nint x;\n";
  assert.equal(
    normalized(leadingComment(source)),
    "Copyright (C) 2011 by Someone\n\nPermission granted.\n",
  );
  assert.equal(leadingComment("int x; /* late */"), "");
});

test("identical texts are printed once, and crates come sorted", () => {
  const mit = { file: "LICENSE-MIT", text: "MIT text\n" };
  const out = render([
    { name: "zed", version: "1.0.0", license: "MIT", repository: null, texts: [mit] },
    {
      name: "abc",
      version: "2.0.0",
      license: "MIT OR Apache-2.0",
      repository: "https://example.org/abc",
      texts: [mit, { file: "LICENSE-APACHE", text: "Apache text\n" }],
    },
  ]);
  assert.ok(out.indexOf("abc 2.0.0") < out.indexOf("zed 1.0.0"));
  assert.match(out, /abc 2\.0\.0: MIT OR Apache-2\.0\n {2}https:\/\/example\.org\/abc\n {2}\[1\]/);
  assert.equal(out.split("MIT text").length - 1, 1);
  assert.match(out, /---- \[1\] used by: abc 2\.0\.0 \(LICENSE-MIT\), zed 1\.0\.0 \(LICENSE-MIT\)/);
  assert.ok(out.endsWith("Apache text\n"));
});

test("every AND term of a licence needs a text of one of its choices", () => {
  const mit = "Permission is hereby granted, free of charge, to any person";
  const unicode = "UNICODE LICENSE V3";
  assert.deepEqual(uncoveredTerms("MIT OR Apache-2.0", [mit]), []);
  assert.deepEqual(uncoveredTerms("MIT/Apache-2.0", [mit]), []);
  assert.deepEqual(uncoveredTerms("(MIT OR Apache-2.0) AND Unicode-3.0", [mit]), ["Unicode-3.0"]);
  assert.deepEqual(uncoveredTerms("(MIT OR Apache-2.0) AND Unicode-3.0", [mit, unicode]), []);
  assert.deepEqual(uncoveredTerms("MIT AND BSD-3-Clause", [mit]), ["BSD-3-Clause"]);
  assert.deepEqual(uncoveredTerms("Made-Up-1.0", [mit]), ["Made-Up-1.0"]);
});
