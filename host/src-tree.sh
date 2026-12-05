#!/usr/bin/env bash
# The system source as it goes into an install's /src: the repository's
# src/ folder, without build output, as a tar on stdout. One definition for
# the factory image (make-persist.sh) and update bundles (update-bundle.sh),
# so what an upgrade merges is exactly what an install would have had.
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
tar -C "$ROOT/src" --exclude=./target --exclude=./astaboot/target --exclude=./pkgs/target \
  --sort=name --owner=0 --group=0 --numeric-owner -cf - .
