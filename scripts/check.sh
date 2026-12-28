#!/usr/bin/env bash
# Runs every check in the repository. Usage: scripts/check.sh [rust|js|repo|quick]...
# With no argument, runs rust, js and repo. `quick` is a fast subset for use while working: format,
# lint, Rust tests (in parallel with cargo-nextest when installed, with fewer random cases), the wasm
# build and the JS tests in Node, and spelling; no browsers, no site. Exits non-zero if any check fails.
set -uo pipefail

cd "$(dirname "$0")/.." || exit 1

groups=("$@")
[ ${#groups[@]} -eq 0 ] && groups=(rust js repo)

failed=()
skipped=()

# pnpm through Corepack, whether or not `corepack enable` was run.
if command -v pnpm >/dev/null 2>&1; then PNPM=(pnpm); else PNPM=(corepack pnpm); fi

step() {
  local name=$1
  shift
  printf '\n== %s\n' "$name"
  if "$@"; then
    printf -- '-- %s: ok\n' "$name"
  else
    printf -- '-- %s: FAILED\n' "$name"
    failed+=("$name")
  fi
}

skip() {
  printf '\n== %s\n-- skipped: %s\n' "$1" "$2"
  skipped+=("$1")
}

rust_checks() {
  step "rust: format" cargo fmt --all --check
  step "rust: clippy" cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
  step "rust: tests" rust_tests
  step "rust: crate layers" node scripts/check-crate-layers.ts
  wasm_build
  if cargo deny --version >/dev/null 2>&1; then
    step "rust: cargo-deny" cargo deny --locked --log-level error check
  else
    skip "rust: cargo-deny" "not installed (cargo install cargo-deny --version 0.22.3 --locked)"
  fi
}

# Skips a wasm step, or fails it when REQUIRE_WASM is set (as CI does).
wasm_unavailable() {
  if [ -n "${REQUIRE_WASM:-}" ]; then
    printf '\n== %s\n-- %s\n-- %s: FAILED\n' "$1" "$2" "$1"
    failed+=("$1")
  else
    skip "$1" "$2"
  fi
}

# Finds the wasm toolchain: the Rust target, and a clang with its llvm-ar for SQLite's C source.
# Sets CLANG and AR, or prints why not and returns 1. CLANG_DIR picks the clang; by default the
# one on PATH, then LLVM's Windows install folder.
wasm_toolchain() {
  if ! rustup target list --installed 2>/dev/null | grep -qx wasm32-unknown-unknown; then
    wasm_reason="target not installed (rustup target add wasm32-unknown-unknown)"
    return 1
  fi
  if [ -n "${CLANG_DIR:-}" ]; then
    CLANG="$CLANG_DIR/clang" AR="$CLANG_DIR/llvm-ar"
  elif command -v clang >/dev/null 2>&1; then
    CLANG=clang AR=llvm-ar
  elif [ -x "/c/Program Files/LLVM/bin/clang.exe" ]; then
    CLANG="C:/Program Files/LLVM/bin/clang.exe" AR="C:/Program Files/LLVM/bin/llvm-ar.exe"
  else
    wasm_reason="clang not found (install LLVM or set CLANG_DIR)"
    return 1
  fi
}

# The crates must build for the web: wasm32-unknown-unknown. The wasm crate (empty on other
# targets) gets its own clippy run there.
wasm_build() {
  if ! wasm_toolchain; then
    wasm_unavailable "rust: wasm build" "$wasm_reason"
    return
  fi
  step "rust: wasm build" env CC_wasm32_unknown_unknown="$CLANG" AR_wasm32_unknown_unknown="$AR" \
    cargo build --locked -p cairndb-core -p cairndb-crypto -p cairndb-sync -p cairndb -p cairndb-wasm --target wasm32-unknown-unknown
  step "rust: wasm clippy" env CC_wasm32_unknown_unknown="$CLANG" AR_wasm32_unknown_unknown="$AR" \
    cargo clippy --locked -p cairndb-wasm -p cairndb-crypto -p cairndb-sync --target wasm32-unknown-unknown -- -D warnings
  # The package's second build, with encryption at rest.
  step "rust: wasm clippy, encryption build" env CC_wasm32_unknown_unknown="$CLANG" AR_wasm32_unknown_unknown="$AR" \
    cargo clippy --locked -p cairndb-wasm --features encryption --target wasm32-unknown-unknown -- -D warnings
  step "rust: wasm clippy, relay on Cloudflare" env CC_wasm32_unknown_unknown="$CLANG" AR_wasm32_unknown_unknown="$AR" \
    cargo clippy --locked -p cairndb-relay-cloudflare -p cairndb-durable-sqlite -p cairndb-relay-sqlite --target wasm32-unknown-unknown -- -D warnings
  # The cryptography's vectors and known-answer tests, and the sync crate's vectors and tests,
  # in WebAssembly too (ADR 0011 section 7), under Node, through wasm-bindgen's test runner.
  if command -v wasm-bindgen-test-runner >/dev/null 2>&1; then
    step "rust: crypto and sync tests in wasm" env CC_wasm32_unknown_unknown="$CLANG" AR_wasm32_unknown_unknown="$AR" \
      CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUNNER=wasm-bindgen-test-runner \
      cargo test --locked -p cairndb-crypto -p cairndb-sync --target wasm32-unknown-unknown
  else
    wasm_unavailable "rust: crypto and sync tests in wasm" \
      "wasm-bindgen-test-runner not found (cargo install wasm-bindgen-cli --version 0.2.129 --locked)"
  fi
}

# The npm package's wasm file: the wasm crate built for release, then wasm-bindgen's glue.
js_wasm_build() {
  if ! wasm_toolchain; then
    wasm_unavailable "js: wasm build" "$wasm_reason"
  elif ! command -v wasm-bindgen >/dev/null 2>&1; then
    wasm_unavailable "js: wasm build" \
      "wasm-bindgen not found (cargo install wasm-bindgen-cli --version 0.2.129 --locked)"
  else
    step "js: wasm build" env CLANG_DIR="${CLANG_DIR:-}" node bindings/js/scripts/build-wasm.ts
  fi
}

# The packages in Chromium, Firefox and WebKit through Playwright, headless. Skipped when the
# browsers are not installed, unless REQUIRE_BROWSERS is set (as CI does).
js_browser_tests() {
  if [ ! -f bindings/js/src/wasm/cairndb_wasm_bg.wasm ]; then
    skip "js: browser tests" "no wasm build"
    return
  fi
  if ! (cd bindings/js && node scripts/browsers-installed.ts); then
    if [ -n "${REQUIRE_BROWSERS:-}" ]; then
      printf '\n== js: browser tests\n-- browsers not installed\n-- js: browser tests: FAILED\n'
      failed+=("js: browser tests")
    else
      skip "js: browser tests" "browsers not installed (pnpm --filter cairndb exec playwright install)"
    fi
    return
  fi
  step "js: browser test build" "${PNPM[@]}" -r run build:browser-test
  step "js: browser tests" "${PNPM[@]}" -r run test:browser
  js_vectors_in_browser
}

# The encryption vectors (pages, WAL frames, key files) in headless Chromium: the crypto crate's
# wasm tests, served by wasm-bindgen-test-runner and opened by Playwright. The runner path is
# relative to the crate's folder, where cargo runs it.
js_vectors_in_browser() {
  if ! wasm_toolchain || ! command -v wasm-bindgen-test-runner >/dev/null 2>&1; then
    wasm_unavailable "js: encryption vectors in Chromium" "no wasm toolchain or wasm-bindgen-test-runner"
    return
  fi
  step "js: encryption vectors in Chromium" env CC_wasm32_unknown_unknown="$CLANG" AR_wasm32_unknown_unknown="$AR" \
    CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUNNER="node ../../bindings/js/scripts/wasm-test-in-browser.ts" \
    cargo test --locked -p cairndb-crypto --target wasm32-unknown-unknown --test at_rest --test key_file --test stream --test vectors
}

js_checks() {
  if [ ! -d node_modules ]; then
    step "js: install" "${PNPM[@]}" install --frozen-lockfile
  fi
  step "js: lint and format" "${PNPM[@]}" exec biome ci .
  step "js: typecheck scripts" "${PNPM[@]}" exec tsc -p tsconfig.json
  step "js: typecheck packages" "${PNPM[@]}" -r run typecheck
  js_wasm_build
  # The relay program, which the sync tests and the sync example run on localhost.
  step "js: relay program for the sync tests" cargo build --locked -p cairndb-relay-server
  step "js: tests" "${PNPM[@]}" -r run test
  js_relay_on_cloudflare
  step "js: build" "${PNPM[@]}" -r --filter '!cairndb-site' run build
  js_size
  js_readme_node
  js_sync_example
  js_browser_tests
  js_packed_install
  site_checks
}

# The relay on Cloudflare, in Cloudflare's runtime on this computer (relay/server/cloudflare).
js_relay_on_cloudflare() {
  if [ ! -f bindings/js/src/wasm/encryption/cairndb_wasm_bg.wasm ]; then
    skip "js: relay on Cloudflare" "no wasm build"
    return
  fi
  step "js: relay on Cloudflare, build" env CLANG_DIR="${CLANG_DIR:-}" node relay/server/cloudflare/scripts/build.ts
  step "js: relay on Cloudflare, tests" node relay/server/cloudflare/scripts/test.ts
}

# What a browser downloads of the package, against the limits in bindings/js/size-limits.json.
js_size() {
  if [ ! -f bindings/js/dist/wasm/encryption/cairndb_wasm_bg.wasm ]; then
    skip "js: download size" "no wasm build"
    return
  fi
  step "js: download size" node bindings/js/scripts/check-size.ts
}

# The packed packages installed into a new project, which type-checks and runs the README
# quickstart (scripts/packed-install.ts). It needs the npm registry, so it runs only when
# PACKED_INSTALL is set.
js_packed_install() {
  if [ -z "${PACKED_INSTALL:-}" ]; then
    skip "js: packed install" "needs the network; set PACKED_INSTALL=1 to run it"
  elif [ ! -f bindings/js/src/wasm/cairndb_wasm_bg.wasm ]; then
    wasm_unavailable "js: packed install" "no wasm build"
  else
    step "js: packed install" node scripts/packed-install.ts
  fi
}

# The documentation site (site/): built with every link and anchor checked, and its code
# samples type-checked by the build and run in Node.
site_checks() {
  step "site: build, links checked" "${PNPM[@]}" --filter cairndb-site run build
  if [ ! -f bindings/js/dist/wasm/cairndb_wasm_bg.wasm ]; then
    skip "site: samples in Node" "no wasm build"
    return
  fi
  step "site: samples in Node" "${PNPM[@]}" --filter cairndb-site run test:samples
}

# Two devices syncing through the relay program, paired with a typed code (examples/sync-notes).
js_sync_example() {
  if [ ! -f bindings/js/dist/wasm/encryption/cairndb_wasm_bg.wasm ]; then
    skip "js: sync example in Node" "no wasm build"
    return
  fi
  step "js: sync example in Node" "${PNPM[@]}" --filter cairndb-example-sync-notes run test:node
}

# The README's quickstart, taken from the README and run as written in Node (examples/readme).
# Its browser run is part of the browser tests.
js_readme_node() {
  if [ ! -f bindings/js/dist/wasm/cairndb_wasm_bg.wasm ]; then
    skip "js: readme quickstart in Node" "no wasm build"
    return
  fi
  step "js: readme quickstart in Node" "${PNPM[@]}" --filter cairndb-example-readme run test:node
}

# The fast subset (see the top of this file). The full groups still run before a merge.
# The Rust tests: in parallel with cargo-nextest when it is installed, then the doc tests,
# which nextest does not run; otherwise cargo test. Either way every test runs, past a failure.
rust_tests() {
  if cargo nextest --version >/dev/null 2>&1; then
    local result=0
    cargo nextest run --locked --workspace --all-features --no-fail-fast --status-level fail || result=1
    cargo test --locked --workspace --all-features --doc || result=1
    return "$result"
  else
    cargo test --locked --workspace --all-features --no-fail-fast
  fi
}

# The Rust tests with smaller random-case counts, for the quick checks. A value already set in
# the environment wins.
rust_tests_quick() {
  CAIRNDB_MERGE_CASES="${CAIRNDB_MERGE_CASES:-500}" \
    CAIRNDB_STATED_CASES="${CAIRNDB_STATED_CASES:-40}" \
    CAIRNDB_LOCAL_EDIT_CASES="${CAIRNDB_LOCAL_EDIT_CASES:-200}" \
    CAIRNDB_MIGRATE_CASES="${CAIRNDB_MIGRATE_CASES:-200}" \
    CAIRNDB_LIVE_CASES="${CAIRNDB_LIVE_CASES:-50}" \
    CAIRNDB_TAKEBACK_CASES="${CAIRNDB_TAKEBACK_CASES:-100}" \
    CAIRNDB_CRASH_KILLS="${CAIRNDB_CRASH_KILLS:-5}" \
    rust_tests
}

quick_checks() {
  if [ ! -d node_modules ]; then
    step "js: install" "${PNPM[@]}" install --frozen-lockfile
  fi
  step "rust: format" cargo fmt --all --check
  step "rust: clippy" cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
  # Fewer random cases than the full run, which keeps every default.
  step "rust: tests (fewer random cases)" rust_tests_quick
  step "js: lint and format" "${PNPM[@]}" exec biome ci .
  step "js: typecheck packages" "${PNPM[@]}" -r run typecheck
  js_wasm_build
  step "js: tests" "${PNPM[@]}" -r run test
  step "repo: spelling" "${PNPM[@]}" exec cspell --no-progress --gitignore "**/*.md"
}

repo_checks() {
  step "repo: spelling" "${PNPM[@]}" exec cspell --no-progress --gitignore "**/*.md"
  step "repo: vector schemas" node scripts/check-vectors.ts
  step "repo: script tests" node --test scripts/*.test.ts
  step "repo: third-party notices current" node scripts/third-party-notices.ts --check
  if command -v actionlint >/dev/null 2>&1; then
    step "repo: workflows" actionlint
  else
    skip "repo: workflows" "actionlint not installed"
  fi
  if command -v shellcheck >/dev/null 2>&1; then
    step "repo: shell scripts" shellcheck scripts/*.sh
  else
    skip "repo: shell scripts" "shellcheck not installed"
  fi
}

for group in "${groups[@]}"; do
  case "$group" in
    rust) rust_checks ;;
    js) js_checks ;;
    repo) repo_checks ;;
    quick) quick_checks ;;
    *)
      echo "unknown group: $group (use rust, js, repo or quick)" >&2
      exit 2
      ;;
  esac
done

printf '\n'
[ ${#skipped[@]} -gt 0 ] && printf 'skipped: %s\n' "${skipped[@]}"
if [ ${#failed[@]} -gt 0 ]; then
  printf 'FAILED: %s\n' "${failed[@]}"
  exit 1
fi
echo "all checks passed"
