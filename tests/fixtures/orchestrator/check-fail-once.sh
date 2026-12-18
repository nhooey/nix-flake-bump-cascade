#!/bin/sh
if [ ! -f "__MARKER__" ]; then
  touch "__MARKER__"
  echo "transient check failure" >&2
  exit 1
fi
exit 0
