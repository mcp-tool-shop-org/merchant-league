#!/usr/bin/env bash
# A tripwire: fails when the repository's text names an XRPL Mainnet or
# Devnet endpoint. Merchant League plays on the Testnet only.
#
# This is not the guarantee. The guarantee is in the code and its tests:
# league-ledger builds a Testnet client only after the server reports
# network id 1 (`require_testnet`), and `cargo test` proves that every other
# id, and a missing one, is refused. This script only catches a Mainnet or
# Devnet host written out in plain text. It cannot see a host assembled at
# compile time (`concat!`, `\x` escapes) or a provider it doesn't list.
# Review catches those.
#
# There is no allow marker. A line that trips this is reworded or removed.
# scripts/test-guards.sh plants every pattern below, and near misses that
# must pass.
set -euo pipefail
for arg in "$@"; do
  case "$arg" in
    --help|-h)
      cat <<'EOF'
Usage: bash scripts/check-testnet-only.sh [--help|-h]

Scan the repository for plain-text XRPL Mainnet or Devnet endpoints (Testnet only).
Exits 0 if clean, 1 if violations are found, 2 on grep error.
EOF
      exit 0
      ;;
  esac
done
cd "$(dirname "$0")/.."

# The whole repository, except what Git and Cargo generate and the vendored
# crate. The vendored crate is third-party source; its Mainnet defaults sit
# in a module the build leaves out (vendor/xrpl-rust/VENDORED.md). This
# script and its tests name the patterns, so they are skipped too.
skip_dirs=(--exclude-dir=.git --exclude-dir=target --exclude-dir=vendor --exclude-dir=node_modules --exclude-dir=dist --exclude-dir=.astro)
self='^\./scripts/(check-testnet-only|test-guards)\.sh:'

hosts=(
  "(^|[^a-z0-9-])([a-z0-9-]+\.)*ripple\.com($|[^a-z0-9.-])"   # any ripple.com host; the Testnet is rippletest.net
  "(^|[^a-z0-9_-])xrplcluster\.com($|[^a-z0-9.-])"           # Mainnet clusters and providers
  "(^|[^a-z0-9_-])xrpl\.ws($|[^a-z0-9.-])"
  "(^|[^a-z0-9_-])xrpl\.link($|[^a-z0-9.-])"
  "(^|[^a-z0-9_-])xrpl\.to($|[^a-z0-9.-])"
  "(^|[^a-z0-9_-])mainnet\.xrpl-labs\.com($|[^a-z0-9.-])"
  "(^|[^a-z0-9_-])xrpscan\.com($|[^a-z0-9.-])"               # Mainnet explorers
  "(^|[^a-z0-9.-])((www|dev)\.)?bithomp\.com($|[^a-z0-9.-])" # bare, www. and dev. (test.bithomp.com is the Testnet's)
  "(^|[^a-z0-9_-])livenet\.xrpl\.org($|[^a-z0-9.-])"
  "(^|[^a-z0-9_-])xrpl\.org/mainnet($|[^a-z0-9_-])"
  "(https?|wss?)://[^[:space:]\"'<>)]*(mainnet|livenet)"    # any URL that says mainnet or livenet
  "(^|[^a-z0-9_-])devnet\.rippletest\.net($|[^a-z0-9.-])"    # Devnet
  "(^|[^a-z0-9_-])devnet\.xrpl\.org($|[^a-z0-9.-])"          # the Devnet explorer
)
pattern=$(IFS='|'; echo "${hosts[*]}")

rc=0
raw_hits=$(grep -rnIiE "${skip_dirs[@]}" "$pattern" .) || rc=$?
if [ "$rc" -gt 1 ]; then
  echo "[check-testnet-only] FAIL: grep exited with code $rc" >&2
  exit 2
fi
hits=""
if [ -n "$raw_hits" ]; then
  vrc=0
  hits=$(printf '%s\n' "$raw_hits" | grep -vE "$self") || vrc=$?
  if [ "$vrc" -gt 1 ]; then
    echo "[check-testnet-only] FAIL: filter grep exited with code $vrc" >&2
    exit 2
  fi
fi
if [ -n "$hits" ]; then
  echo "[check-testnet-only] FAIL: a Mainnet or Devnet endpoint is named. Merchant League is Testnet only."
  echo "$hits"
  exit 1
fi

echo "[check-testnet-only] OK: no Mainnet or Devnet endpoint is named. (The guarantee is require_testnet and its tests.)"
