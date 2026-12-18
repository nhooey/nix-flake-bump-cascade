#!/bin/sh
printf '%s | %s\n' "$PWD" "$*" >> "$CALL_LOG"
exit 0
