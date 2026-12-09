#!/usr/bin/env bash
# Runs every check in the repository. Usage: scripts/check.sh [rust|js|repo]...
# With no argument, runs all three groups. Exits non-zero if any check fails.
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
  step "rust: clippy" cargo clippy --workspace --all-targets --all-features -- -D warnings
  step "rust: tests" cargo test --workspace --all-features
  step "rust: crate layers" node scripts/check-crate-layers.ts
  wasm_build
  if cargo deny --version >/dev/null 2>&1; then
    step "rust: cargo-deny" cargo deny --log-level error check
  else
    skip "rust: cargo-deny" "not installed (cargo install cargo-deny --locked)"
  fi
}

# Skips the wasm build, or fails it when REQUIRE_WASM is set (as CI does).
wasm_unavailable() {
  if [ -n "${REQUIRE_WASM:-}" ]; then
    printf '\n== rust: wasm build\n-- %s\n-- rust: wasm build: FAILED\n' "$1"
    failed+=("rust: wasm build")
  else
    skip "rust: wasm build" "$1"
  fi
}

# The core must build for the web: wasm32-unknown-unknown, with SQLite's C source compiled by
# clang. CLANG_DIR picks the clang; by default the one on PATH, then LLVM's Windows install folder.
wasm_build() {
  if ! rustup target list --installed 2>/dev/null | grep -qx wasm32-unknown-unknown; then
    wasm_unavailable "target not installed (rustup target add wasm32-unknown-unknown)"
    return
  fi
  local clang ar
  if [ -n "${CLANG_DIR:-}" ]; then
    clang="$CLANG_DIR/clang" ar="$CLANG_DIR/llvm-ar"
  elif command -v clang >/dev/null 2>&1; then
    clang=clang ar=llvm-ar
  elif [ -x "/c/Program Files/LLVM/bin/clang.exe" ]; then
    clang="C:/Program Files/LLVM/bin/clang.exe" ar="C:/Program Files/LLVM/bin/llvm-ar.exe"
  else
    wasm_unavailable "clang not found (install LLVM or set CLANG_DIR)"
    return
  fi
  step "rust: wasm build" env CC_wasm32_unknown_unknown="$clang" AR_wasm32_unknown_unknown="$ar" \
    cargo build -p cairndb-core -p cairndb --target wasm32-unknown-unknown
}

js_checks() {
  if [ ! -d node_modules ]; then
    step "js: install" "${PNPM[@]}" install --frozen-lockfile
  fi
  step "js: lint and format" "${PNPM[@]}" exec biome ci .
  step "js: typecheck scripts" "${PNPM[@]}" exec tsc -p tsconfig.json
  step "js: typecheck packages" "${PNPM[@]}" -r run typecheck
  step "js: tests" "${PNPM[@]}" -r run test
  step "js: build" "${PNPM[@]}" -r run build
}

repo_checks() {
  step "repo: spelling" "${PNPM[@]}" exec cspell --no-progress --gitignore "**/*.md"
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
    *)
      echo "unknown group: $group (use rust, js or repo)" >&2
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
