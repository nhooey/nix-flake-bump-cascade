#!/bin/sh
printf '%s\n' "$*" >> "__LOG_FILE__"
if [ "$1" = "run" ] && [ "$2" = "--class" ] && [ "$3" = "batch" ] && [ "$4" = "--" ]; then
  shift 4
  exec "$@"
fi
exit 99
