#!/usr/bin/env bash
# Runs `cargo deny check advisories` when the dependency graph or its policy changed:
# when Cargo.lock, deny.toml or mise.toml (the cargo-deny pin) differs from the base.
# New advisories against an unchanged graph are reported by the daily Advisories workflow.
#
# The base is $ADVISORIES_BASE when set (for a PR, CI passes the first parent of the merge
# commit it checks out), otherwise the merge base with origin/main. With no base to compare
# against, advisories always run.
set -euo pipefail

base=${ADVISORIES_BASE:-$(git merge-base HEAD origin/main 2>/dev/null || true)}
if [[ -n $base ]] && git diff --quiet "$base" -- Cargo.lock deny.toml mise.toml; then
	echo "Cargo.lock, deny.toml and mise.toml are unchanged; skipping advisories."
	exit 0
fi
exec cargo deny check advisories
