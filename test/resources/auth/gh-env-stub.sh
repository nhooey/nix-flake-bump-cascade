#!/bin/sh
set -eu

if [ -n "${GH_ENV_LOG:-}" ]; then
  printf 'GITHUB_TOKEN=%s\nNIX_CONFIG=%s\n' "${GITHUB_TOKEN-}" "${NIX_CONFIG-}" >>"$GH_ENV_LOG"
fi

exec "$GH_DELEGATE_BIN" "$@"
