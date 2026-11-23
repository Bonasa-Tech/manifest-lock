#!/usr/bin/env bash
# Downloads the Manifest program that is live on mainnet into
# tests/fixtures/manifest.so, so the integration tests run the lock against
# exactly the binary it will CPI into. Read-only: one RPC read, no signing.
#
#   scripts/fetch-manifest.sh            # public mainnet RPC
#   RPC_URL=https://... scripts/fetch-manifest.sh
set -euo pipefail
cd "$(dirname "$0")/.."
MANIFEST=MNFSTqtC93rEfYHB6hF82sKdZpUDFWkViLByLd1k1Ms
solana program dump --url "${RPC_URL:-https://api.mainnet-beta.solana.com}" \
  "$MANIFEST" tests/fixtures/manifest.so
sha256sum tests/fixtures/manifest.so
