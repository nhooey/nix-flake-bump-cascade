#!/bin/sh
printf '%s\n' "$PWD" >> "$CALL_LOG"
echo 'error: attribute removedOutput missing' >&2
exit 1
