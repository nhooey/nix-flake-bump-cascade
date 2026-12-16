#!/bin/sh
set -eu

if [ -n "${SECRETSPEC_TRAP_LOG:-}" ]; then
  echo "$@" >>"$SECRETSPEC_TRAP_LOG"
fi
exit 99
