#!/usr/bin/env bash
# The C compiler for check:lint's aarch64-apple-darwin clippy run on Linux: the Zig that mise pins,
# so that the bundled SQLite needs no macOS toolchain. What it compiles is never linked.
set -euo pipefail

args=()
for arg in "$@"; do
  case $arg in
    # cc-rs passes Rust's target triple, which Zig can't parse, and Apple clang's flags for the
    # architecture and the oldest macOS, which Zig rejects.
    --target=* | -arch | arm64 | -mmacosx-version-min=*) ;;
    *) args+=("$arg") ;;
  esac
done
exec zig cc -target aarch64-macos "${args[@]}"
