#!/bin/sh
set -eu

if [ -n "${MARSHAL_ENV_LOG:-}" ]; then
  printf 'GITHUB_TOKEN=%s\n' "${GITHUB_TOKEN-}" >>"$MARSHAL_ENV_LOG"
fi
echo "created: https://github.com/octo/consumer/pull/9"
