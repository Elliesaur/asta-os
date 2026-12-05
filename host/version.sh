#!/usr/bin/env bash
# This build's version, as the boot image records it (/etc/asta/version) and
# update bundles name it: a number that grows with every commit on the
# branch, the commit, and the seed fingerprint it was built against.
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
# Versions up to 129 were handed out before this repository's history
# starts, so counting begins above them and installed systems still see
# every new build as newer.
BASE=147
echo "version $((BASE + $(git -C "$ROOT" rev-list --count HEAD 2>/dev/null || echo 0)))"
echo "commit $(git -C "$ROOT" rev-parse HEAD 2>/dev/null || echo unknown)"
echo "seed $("$ROOT/seed/cache.sh" fingerprint)"
