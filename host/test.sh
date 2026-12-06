#!/usr/bin/env bash
# Asta's tests.
#   host/test.sh                the basic test: builds what's cheap, boots twice, grades on the host
#   host/test.sh NAME [ARGS]    one of the others, on what host/build.sh built:
#                               install, sound, clipboard, recovery, upgrade, seed-upgrade, local-boot,
#                               world-direct
#   host/test.sh all            every one of them, in that order, after the basic test
set -euo pipefail
# Build output must not depend on the builder's umask (a common 0002 would make
# directories group-writable, which Asta refuses for the programs it runs as root).
umask 022
HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(dirname "$HERE")
case "${1:-}" in
  install) shift; exec python3 "$HERE/asta.py" test-install "$@" ;;
  sound|clipboard|recovery|upgrade) n=$1; shift; exec python3 -u "$HERE/tests/$n.py" "$@" ;;
  seed-upgrade|local-boot|world-direct) n=${1//-/_}; shift; exec python3 -u "$HERE/tests/$n.py" "$@" ;;
  all)
    "$0"
    for n in install sound clipboard world-direct recovery upgrade seed-upgrade local-boot; do
      # These two boot the live ISO, which must be as new as the boot image.
      case $n in install|recovery) "$HERE/build-iso.sh" ;; esac
      echo "== host/test.sh $n"
      "$0" "$n"
    done
    exit 0 ;;
esac
# Always rebuild what's cheap, so a pass never comes from stale images. The seed
# itself isn't rebuilt here (seed/build.sh); build-image.sh includes it if present.
python3 "$HERE/asta.py" preflight
"$HERE/build-agent.sh"
"$HERE/build-kernel.sh"
"$HERE/build-image.sh"
exec python3 "$HERE/asta.py" test "$@"
