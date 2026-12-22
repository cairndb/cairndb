#!/usr/bin/env bash
# Compares the benchmarks of two commits.
#
# Usage: scripts/bench-compare.sh BASE [HEAD] [-- CRITERION-ARGUMENTS...]
#
# Runs the criterion benchmarks (`compare` and `slow_spots` of crates/cairndb) at BASE and saves
# them as the baseline `base`, then runs them at HEAD and prints each change against BASE. HEAD
# defaults to the working tree. BASE and HEAD are anything git can check out: a commit, a branch
# or a tag; both must have the benchmarks. Arguments after `--` go to criterion, for example a
# filter: scripts/bench-compare.sh main -- "insert one". Benchmarks that only HEAD has are run
# without a comparison.
#
# The two commits are checked out in temporary git worktrees, which are removed at the end. Each
# run builds in its own target folder: with one shared folder, cargo can take the other run's
# build as up to date (the files of a fresh checkout are newer than the working tree's) and
# measure the same code twice. Criterion keeps its baselines in this checkout's
# `target/criterion`, which both runs share.
set -euo pipefail

cd "$(dirname "$0")/.." || exit 1

if [ $# -lt 1 ] || [ "$1" = "--" ]; then
  echo "usage: scripts/bench-compare.sh BASE [HEAD] [-- CRITERION-ARGUMENTS...]" >&2
  exit 2
fi
base=$1
shift
head=""
if [ $# -gt 0 ] && [ "$1" != "--" ]; then
  head=$1
  shift
fi
[ "${1:-}" = "--" ] && shift

# A commit id for a name: a local name first, then a remote branch (CI checks out only the
# branch it runs on). Also keeps a name starting with `-` from being read as an option.
resolve() {
  git rev-parse --verify --quiet "$1^{commit}" ||
    git rev-parse --verify --quiet "origin/$1^{commit}" ||
    { echo "not a commit: $1" >&2; exit 2; }
}
base_commit=$(resolve "$base")
head_commit=""
[ -n "$head" ] && head_commit=$(resolve "$head")

export CRITERION_HOME="$PWD/target/criterion"
work=$(mktemp -d)
cleanup() {
  git worktree remove --force "$work/base" >/dev/null 2>&1 || true
  git worktree remove --force "$work/head" >/dev/null 2>&1 || true
  rm -rf "$work"
}
trap cleanup EXIT

# Runs the benchmarks of the checkout in $1, built in $2.
run() {
  (cd "$1" && CARGO_TARGET_DIR="$2" cargo bench --locked -p cairndb --bench compare --bench slow_spots -- "${@:3}")
}

git worktree add --detach "$work/base" "$base_commit" >/dev/null
printf '\n== benchmarks at %s (saved as the baseline "base")\n' "$base"
run "$work/base" "$work/target-base" --save-baseline base ${@+"$@"}

if [ -n "$head" ]; then
  git worktree add --detach "$work/head" "$head_commit" >/dev/null
  printf '\n== benchmarks at %s, against %s\n' "$head" "$base"
  run "$work/head" "$work/target-head" --baseline-lenient base ${@+"$@"}
else
  printf '\n== benchmarks of the working tree, against %s\n' "$base"
  run . "$PWD/target" --baseline-lenient base ${@+"$@"}
fi
