#!/bin/sh
sed -i.bak 's/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb/g' flake.lock && rm -f flake.lock.bak
if [ ! -f "__MARKER__" ]; then
  touch "__MARKER__"
  echo dirty > stale-artifact.txt
fi
