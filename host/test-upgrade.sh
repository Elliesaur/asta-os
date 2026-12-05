#!/usr/bin/env bash
# The in-place upgrade test (host/test-upgrade.py): three boots of one disk.
set -euo pipefail
exec python3 "$(dirname "$0")/test-upgrade.py" "$@"
