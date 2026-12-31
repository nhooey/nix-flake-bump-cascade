#!/bin/sh
set -eu
ls -A "__AGENT_RUNS_DIR__" | wc -l | tr -d ' ' > "__COUNT_FILE__"
cp "__AGENT_RUNS_DIR__"/*.json "__CAPTURE_FILE__"
cat > flake.lock <<'EOF'
{"nodes":{"root":{"inputs":{"leaf":"leaf"}},"leaf":{"original":{"type":"github","owner":"octo","repo":"leaf"},"locked":{"type":"github","owner":"octo","repo":"leaf","rev":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}}},"root":"root","version":7}
EOF
exit 0
