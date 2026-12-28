#!/usr/bin/env bash
# The C compiler for check:clippy-macos's aarch64-apple-darwin run on Linux: the Zig that mise pins,
# so that the bundled SQLite needs no macOS toolchain. What it compiles is never linked.
set -euo pipefail

args=()
for arg in "$@"; do
  # cc-rs passes an LLVM target triple for Apple, which Zig can't parse.
  [[ $arg == --target=* ]] || args+=("$arg")
done
exec zig cc -target aarch64-macos "${args[@]}"
