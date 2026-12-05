#!/usr/bin/env bash
# The sound test (host/test-sound.py).
set -euo pipefail
exec python3 "$(dirname "$0")/test-sound.py" "$@"
