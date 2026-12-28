#!/usr/bin/env bash
# Runs the relay's load test (relay/server/program/tests/load): the relay program as a process of
# its own on this computer, with many devices connected to it over 127.0.0.1. Prints what it
# measured.
#
# Usage: scripts/relay-load.sh [connections] [part of a test's name]
#
# 200 connections unless given. The parts run one after another, each for less than three minutes.
# Use the computer for nothing else meanwhile. Not part of the checks.
set -euo pipefail

cd "$(dirname "$0")/.." || exit 1
export CAIRNDB_LOAD_CONNECTIONS="${1:-200}"
cargo test --locked --release -p cairndb-relay-server --test load -- \
  --ignored --nocapture --test-threads=1 "${@:2}"
