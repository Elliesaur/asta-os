#!/usr/bin/env bash
# The local boot image test (host/test-local-boot.py): five boots of one disk.
set -euo pipefail
exec python3 "$(dirname "$0")/test-local-boot.py" "$@"
