#!/usr/bin/env bash
# The C compiler for x86_64 musl (.cargo/config.toml): the Zig that mise pins, so that the
# bundled SQLite needs no musl-gcc.
set -euo pipefail

args=()
for arg in "$@"; do
  # cc-rs passes Rust's target triple, which Zig can't parse.
  [[ $arg == --target=* ]] || args+=("$arg")
done
# Zig adds UBSan checks to unoptimised C, and rustc's link has no runtime for them.
exec zig cc -target x86_64-linux-musl -fno-sanitize=undefined "${args[@]}"
