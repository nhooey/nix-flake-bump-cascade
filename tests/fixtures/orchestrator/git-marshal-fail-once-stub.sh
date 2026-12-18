#!/bin/sh
if [ ! -f "__MARKER__" ]; then
  touch "__MARKER__"
  echo "transient pr failure" >&2
  exit 1
fi
echo "created: https://github.com/octo/consumer/pull/19"
