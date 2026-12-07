#!/bin/sh
set -eu

if [ -n "${NIX_ENV_LOG:-}" ]; then
  printf 'NIX_CONFIG=%s\nGITHUB_TOKEN=%s\n' "${NIX_CONFIG-}" "${GITHUB_TOKEN-}" >>"$NIX_ENV_LOG"
fi
echo '' >>flake.lock
