#!/usr/bin/env bash
# Build everything for M0: agent + init, the kernel, and the qcow2 disk image.
set -euo pipefail
# Build output must not depend on the builder's umask (a common 0002 would make
# directories group-writable, which Asta refuses for the programs it runs as root).
umask 022
HERE=$(cd "$(dirname "$0")" && pwd)
python3 "$HERE/asta.py" preflight
"$HERE/build-agent.sh"
"$HERE/build-kernel.sh"
"$HERE/build-image.sh"
