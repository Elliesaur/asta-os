#!/usr/bin/env bash
# The GUI clipboard test (host/test-clipboard.py): boots the built image once.
set -euo pipefail
exec python3 "$(dirname "$0")/test-clipboard.py" "$@"
