#!/usr/bin/env bash
# Build Asta's boot image on the host: out/bzImage (also a UEFI program).
# The recipe is src/boot/build.sh, the same one Asta uses to rebuild itself;
# this fetches the pinned kernel source and writes the version file.
set -euo pipefail
umask 022
ROOT=$(cd "$(dirname "$0")/.." && pwd)
source "$ROOT/src/boot/versions.env"
BUILD=$ROOT/build
BIN=$BUILD/bin
mkdir -p "$BUILD/dl" "$ROOT/out"

tarball=$BUILD/dl/linux-$KERNEL_VERSION.tar.xz
if [ ! -f "$tarball" ]; then
  echo "== downloading linux $KERNEL_VERSION"
  curl -fSL --retry 3 -o "$tarball.part" "$KERNEL_URL"
  mv "$tarball.part" "$tarball"
fi
echo "$KERNEL_SHA256  $tarball" | sha256sum -c --quiet - ||
  { rm -f "$tarball"; echo "kernel tarball hash mismatch (removed it; run again to re-download)" >&2; exit 1; }

# The boot image's copy of Asta's licence must be the repository's.
cmp -s "$ROOT/LICENSE" "$ROOT/src/boot/rootfs/asta/licenses/asta-LICENSE" ||
  { echo "src/boot/rootfs/asta/licenses/asta-LICENSE differs from LICENSE: copy it over" >&2; exit 1; }
for b in init agent; do
  [ -x "$BIN/$b" ] || { echo "missing $BIN/$b: run host/build-agent.sh first" >&2; exit 1; }
done

# Tests only: ASTA_TEST_VERSION=FILE builds an image that says it's another
# version (or seed), into ASTA_TEST_KERNEL_OUT; build/version is left alone.
version_file=$BUILD/version
kernel_out=$ROOT/out/bzImage
if [ -n "${ASTA_TEST_VERSION:-}" ]; then
  version_file=$BUILD/version-test
  cp "$ASTA_TEST_VERSION" "$version_file"
  kernel_out=${ASTA_TEST_KERNEL_OUT:?ASTA_TEST_VERSION needs ASTA_TEST_KERNEL_OUT}
else
  "$ROOT/host/version.sh" > "$version_file"
fi
exec "$ROOT/src/boot/build.sh" "$BIN" "$version_file" "$tarball" "$BUILD" "$kernel_out"
