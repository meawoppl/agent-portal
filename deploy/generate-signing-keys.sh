#!/usr/bin/env bash
# Generate both signing keys on this host, once. Linking a complete temporary
# file wins atomically even if two setup processes run at the same time.
set -euo pipefail
cd "$(dirname "$0")"
umask 077
if [[ -e .signing.env ]]; then
  echo 'deploy/.signing.env already exists; keeping current signing keys.'
  exit 0
fi
tmp=$(mktemp .signing.env.XXXXXX)
trap 'rm -f "$tmp"' EXIT
for name in SESSION_SECRET LAUNCHER_JWT_SECRET; do
  printf '%s=' "$name" >> "$tmp"
  openssl rand -hex 64 >> "$tmp"
done
ln "$tmp" .signing.env
echo 'Created deploy/.signing.env (mode 600). Keep it on this host.'
