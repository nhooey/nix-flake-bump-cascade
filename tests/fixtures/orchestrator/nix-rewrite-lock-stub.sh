#!/bin/sh
cat > flake.lock <<'EOF'
{"nodes":{"root":{"inputs":{"leaf":"leaf"}},"leaf":{"original":{"type":"github","owner":"octo","repo":"leaf"},"locked":{"type":"github","owner":"octo","repo":"leaf","rev":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}}},"root":"root","version":7}
EOF
exit 0
