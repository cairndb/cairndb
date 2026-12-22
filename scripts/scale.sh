#!/usr/bin/env bash
# Runs the scale test: 1,000,000 records and 100,000 changes in a database file, then opening,
# queries with and without an index, export, import and peak memory. Prints what it measured.
#
# Usage: scripts/scale.sh
#
# Takes several minutes in a release build. CAIRNDB_SCALE_RECORDS and CAIRNDB_SCALE_CHANGES
# change the sizes. The numbers are kept in crates/cairndb/benches/README.md. Not part of the
# checks.
set -euo pipefail

cd "$(dirname "$0")/.." || exit 1
cargo test --locked --release -p cairndb --test scale -- --ignored --nocapture
