#!/usr/bin/env bash
# The recovery test (host/test-recovery.py).
set -euo pipefail
exec python3 "$(dirname "$0")/test-recovery.py" "$@"
