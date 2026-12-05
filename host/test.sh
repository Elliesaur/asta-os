#!/usr/bin/env bash
# The M0 basic test. Builds if needed, then boots twice and grades on the host.
set -euo pipefail
# Build output must not depend on the builder's umask (a common 0002 would make
# directories group-writable, which Asta refuses for the programs it runs as root).
umask 022
HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(dirname "$HERE")
# Always rebuild what's cheap, so a pass never comes from stale images. The seed
# itself isn't rebuilt here (seed/build.sh); build-image.sh includes it if present.
python3 "$HERE/asta.py" preflight
"$HERE/build-agent.sh"
"$HERE/build-kernel.sh"
"$HERE/build-image.sh"
exec python3 "$HERE/asta.py" test "$@"
