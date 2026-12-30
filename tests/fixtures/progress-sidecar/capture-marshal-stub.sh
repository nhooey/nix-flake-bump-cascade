#!/bin/sh
set -eu
ls -A "__AGENT_RUNS_DIR__" | wc -l | tr -d ' ' > "__COUNT_FILE__"
cp "__AGENT_RUNS_DIR__"/*.json "__CAPTURE_FILE__"
echo "created: https://github.com/octo/consumer/pull/__PR_NUM__"
