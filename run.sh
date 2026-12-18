#!/usr/bin/env bash
# Build everything and start the WarpPay backend from the project root.
# The backend reads its settings from .env (exported below); the CLIs load .env themselves.
set -euo pipefail
cd "$(dirname "$0")"
# Go may be installed per user (no root) under ~/.local/go; harmless if it is not.
export PATH="$PATH:$HOME/.local/go/bin"

if [ ! -f .env ]; then
  echo "missing .env: copy .env.example to .env and fill it in" >&2
  exit 1
fi
set -a
. ./.env
set +a

echo "==> building CLIs (Rust)..."
cargo build --locked --workspace

echo "==> building frontend (Svelte)..."
(cd frontend && npm ci --no-audit --no-fund && npm run build)

echo "==> building backend (Go)..."
(cd backend && go build -o ../warppay-backend .)

echo "==> starting on http://${WARPPAY_LISTEN_ADDR}  (Ctrl+C to stop)"
exec ./warppay-backend
