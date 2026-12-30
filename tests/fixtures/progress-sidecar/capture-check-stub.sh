#!/bin/sh
set -eu
ls -A "__AGENT_RUNS_DIR__" | wc -l | tr -d ' ' > "__COUNT_FILE__"
cp "__AGENT_RUNS_DIR__"/*.json "__CAPTURE_FILE__"
exit __EXIT_CODE__
