#!/bin/sh
set -eu

if [ -n "${SECRETSPEC_STUB_LOG:-}" ]; then
  echo "$@" >>"$SECRETSPEC_STUB_LOG"
fi
printf '%s\n' "${SECRETSPEC_STUB_TOKEN:-}"
