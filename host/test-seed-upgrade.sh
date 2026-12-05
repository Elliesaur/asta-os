#!/usr/bin/env bash
# The seed upgrade test (host/test-seed-upgrade.py): three boots of one disk.
set -euo pipefail
exec python3 "$(dirname "$0")/test-seed-upgrade.py" "$@"
