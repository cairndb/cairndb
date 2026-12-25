/**
 * Builds the wasm files of the package: `crates/cairndb-wasm` for `wasm32-unknown-unknown`, then
 * its JavaScript glue with `wasm-bindgen`, into `src/wasm/` (not committed). It makes two builds:
 * the default one, with no cryptography, and the encryption build (cargo feature `encryption`)
 * in `src/wasm/encryption/`, which only apps that import `cairndb/encryption` load. Then writes
 * `src/error-kinds.ts` (committed) from the core's list of errors, so that the package's error
 * names and hints are the core's; a test checks that the file is up to date.
 *
 * Needs: the Rust target `wasm32-unknown-unknown`, LLVM clang with the wasm32 target (on PATH,
 * in `C:/Program Files/LLVM/bin`, or named by `CLANG_DIR`), and `wasm-bindgen-cli` at the
 * version the workspace pins (`cargo install wasm-bindgen-cli --version 0.2.129 --locked`).
 *
 * Apps download the files compressed, so that is the size that counts (`check-size.ts` keeps it
 * within limits). The Rust profile `wasm` optimises for size (the cryptography for speed), and
 * `.cargo/config.toml` leaves out the parts of SQLite that nothing uses. Binaryen's `wasm-opt` is
 * not run: measured on 2026-12-10 and again on 2026-12-22 (`-Oz`, version 132), the files got 8 to
 * 10 % smaller raw but 5 to 9 % larger compressed.
 *
 * Run: node scripts/build-wasm.ts
 */
import { execFileSync } from "node:child_process";
import { existsSync, mkdirSync, readFileSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { dirname } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const root = fileURLToPath(new URL("../../../", import.meta.url));
const out = fileURLToPath(new URL("../src/wasm/", import.meta.url));

function findClang(): { clang: string; ar: string } {
  const dir = process.env.CLANG_DIR;
  if (dir) return { clang: `${dir}/clang`, ar: `${dir}/llvm-ar` };
  const windows = "C:/Program Files/LLVM/bin";
  try {
    execFileSync("clang", ["--version"], { stdio: "ignore" });
    return { clang: "clang", ar: "llvm-ar" };
  } catch {
    if (existsSync(`${windows}/clang.exe`)) {
      return { clang: `${windows}/clang.exe`, ar: `${windows}/llvm-ar.exe` };
    }
  }
  throw new Error("clang not found: install LLVM or set CLANG_DIR");
}

const { clang, ar } = findClang();

/**
 * The compiler flags that shorten the source paths in the file's panic messages: from the folders
 * of this computer, which hold its user's name, to `<crate>-<version>/src/…` and `library/…`.
 * Added to the flags the environment gives; cargo then ignores `rustflags` of a cargo config, so
 * the stack's size, explained in `.cargo/config.toml`, is given here again.
 */
function rustFlags(): string {
  const run = (command: string, args: string[]) =>
    execFileSync(command, args, { cwd: root, encoding: "utf8", maxBuffer: 256 * 1024 * 1024 });
  const metadata = JSON.parse(run("cargo", ["metadata", "--locked", "--format-version", "1"])) as {
    packages: { source: string | null; manifest_path: string }[];
  };
  const folders = new Set(
    metadata.packages
      .filter(({ source }) => source !== null)
      .map(({ manifest_path }) => dirname(dirname(manifest_path))),
  );
  const library = `${run("rustc", ["--print", "sysroot"]).trim()}/lib/rustlib/src/rust/library`;
  // rustc joins a path with either separator on Windows, and compares it by its parts.
  const given =
    process.env.CARGO_ENCODED_RUSTFLAGS?.split("\x1f") ?? process.env.RUSTFLAGS?.split(/\s+/) ?? [];
  return [
    ...given.filter((flag) => flag !== ""),
    "-Clink-arg=-zstack-size=2097152",
    ...[...folders].map((folder) => `--remap-path-prefix=${folder}=`),
    `--remap-path-prefix=${library}=library`,
  ].join("\x1f");
}

const encodedRustFlags = rustFlags();

/**
 * Takes the comments out of a glue file. Bundlers copy the glue as it is, since the package loads
 * it by address, so what is in it is what browsers download.
 */
function stripComments(glue: string, dir: string): void {
  const stripped = `${dir}/stripped`;
  execFileSync(
    process.execPath,
    [
      fileURLToPath(new URL("../node_modules/typescript/bin/tsc", import.meta.url)),
      "--ignoreConfig",
      ...["--allowJs", "--noCheck", "--removeComments"],
      ...["--target", "esnext", "--module", "esnext", "--types", ""],
      ...["--outDir", stripped, glue],
    ],
    { stdio: "inherit" },
  );
  renameSync(`${stripped}/cairndb_wasm.js`, glue);
  rmSync(stripped, { recursive: true });
}

/** Builds the wasm crate with `features` and writes it and its glue into `dir`. */
function build(features: string[], dir: string): void {
  execFileSync(
    "cargo",
    [
      "build",
      "--locked",
      "-p",
      "cairndb-wasm",
      "--target",
      "wasm32-unknown-unknown",
      "--profile",
      "wasm",
      ...(features.length > 0 ? ["--features", features.join(",")] : []),
    ],
    {
      cwd: root,
      stdio: "inherit",
      env: {
        ...process.env,
        CC_wasm32_unknown_unknown: clang,
        AR_wasm32_unknown_unknown: ar,
        CARGO_ENCODED_RUSTFLAGS: encodedRustFlags,
      },
    },
  );
  mkdirSync(dir, { recursive: true });
  execFileSync(
    "wasm-bindgen",
    [
      "--target",
      "web",
      "--out-dir",
      dir,
      `${root}target/wasm32-unknown-unknown/wasm/cairndb_wasm.wasm`,
    ],
    { stdio: "inherit" },
  );
  stripComments(`${dir}/cairndb_wasm.js`, dir);
  console.log(`wasm build written to ${dir}`);
}

// The repository's scripts/third-party-notices.ts lists these two builds too: keep them the same.
build([], out);
build(["encryption"], `${out}encryption/`);

/** One item of the glue's `errorKinds()`, which lists the core's errors in its order. */
interface ErrorKind {
  code: string;
  hint: string;
  docsAnchor: string;
}

const glue = (await import(pathToFileURL(`${out}cairndb_wasm.js`).href)) as {
  initSync(options: { module: BufferSource }): unknown;
  errorKinds(): ErrorKind[];
};
glue.initSync({ module: readFileSync(`${out}cairndb_wasm_bg.wasm`) });
const kinds = glue.errorKinds();
const errorKindsFile = fileURLToPath(new URL("../src/error-kinds.ts", import.meta.url));
writeFileSync(
  errorKindsFile,
  [
    "/**",
    " * The core's errors (`spec/data-model.md` section 10): written by `scripts/build-wasm.ts` from",
    " * the core's `ErrorKind::ALL`. Do not edit; build the wasm file again instead.",
    " */",
    "",
    "/** The error names of the spec. */",
    "export type ErrorCode =",
    ...kinds.map(
      ({ code }, i) => `  | ${JSON.stringify(code)}${i === kinds.length - 1 ? ";" : ""}`,
    ),
    "",
    "/** The hint of each error, as the core gives it. */",
    "export const hints: Record<ErrorCode, string> = {",
    ...kinds.map(({ code, hint }) => {
      // As the repository's formatter writes it: on one line if it fits in 100 columns.
      const line = `  ${code}: ${JSON.stringify(hint)},`;
      return line.length <= 100 ? line : `  ${code}:\n    ${JSON.stringify(hint)},`;
    }),
    "};",
    "",
    "/** The section of each error on the documentation's error page. */",
    "export const docsAnchors: Record<ErrorCode, string> = {",
    ...kinds.map(({ code, docsAnchor }) => `  ${code}: ${JSON.stringify(docsAnchor)},`),
    "};",
    "",
  ].join("\n"),
);
console.log(`error kinds written to ${errorKindsFile}`);
