#!/bin/sh
repo=""
while [ $# -gt 0 ]; do
  if [ "$1" = "--repo" ]; then repo="$2"; shift 2; else shift; fi
done
case "$repo" in
  *lib-b*) echo "created: https://github.com/octo/lib-b/pull/11" ;;
  *app-b*) echo "created: https://github.com/octo/app-b/pull/12" ;;
  *) echo "created: https://github.com/$repo/pull/99" ;;
esac
