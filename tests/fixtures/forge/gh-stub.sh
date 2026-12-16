#!/bin/sh
set -eu

if [ -n "${GH_STUB_LOG:-}" ]; then
  echo "$@" >>"$GH_STUB_LOG"
fi

if [ "$1" != "api" ]; then
  echo "unsupported subcommand: $1" >&2
  exit 1
fi

if ! jq --exit-status --compact-output --arg ep "$2" 'if has($ep) then .[$ep] else empty end' "$GH_STUB_RESPONSES"; then
  echo "unexpected endpoint: $2" >&2
  exit 1
fi
