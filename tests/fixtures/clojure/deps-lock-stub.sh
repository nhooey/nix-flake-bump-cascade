#!/usr/bin/env bash
set -euo pipefail
echo "deps-lock $(pwd)" >> "__DEPS_LOCK_LOG__"
if [[ "__FAIL__" == "1" ]]; then
  echo "network disabled" >&2
  exit 1
fi
jq '.["mvn-deps"] += [{"mvn-path":"refreshed/marker/1.0/marker-1.0.jar","mvn-repo":"https://repo.example/","hash":"sha256-REFRESHED="}]' deps-lock.json > deps-lock.json.tmp
mv deps-lock.json.tmp deps-lock.json
