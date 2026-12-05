#!/usr/bin/env bash
# Build Asta's boot image: the kernel (tinyconfig + boot/kernel.config) with
# the initramfs built in (the trusted core's programs and boot/rootfs, listed
# in boot/initramfs.list.in) and the command line. The image is also a UEFI
# program (the kernel's EFI stub), which AstaBoot starts.
#
# One recipe for both builders: the host (host/build-kernel.sh) and Asta
# itself (gen build --boot, and upgrades of machines with their own changes).
#
#   boot/build.sh BIN VERSION TARBALL WORK OUT
#     BIN      the folder with the built programs (init, asta, gen, ...)
#     VERSION  the file that becomes /etc/asta/version
#     TARBALL  the kernel source, as boot/versions.env names it (checked here)
#     WORK     where it's unpacked and built (WORK/linux-VERSION, WORK/kernel)
#     OUT      the boot image
set -euo pipefail
# Output must not depend on the builder's umask (a common 0002 would make
# directories group-writable, which Asta refuses for the programs it runs as root).
umask 022
BOOT=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=versions.env
source "$BOOT/versions.env"
[ $# = 5 ] || { sed -n '10,15p' "$0" | sed 's/^# \{0,1\}//' >&2; exit 2; }
BIN=$1 VERSION=$2 TARBALL=$3 WORK=$4 OUT=$5
SRC=$WORK/linux-$KERNEL_VERSION
OBJ=$WORK/kernel
mkdir -p "$WORK" "$OBJ"

echo "$KERNEL_SHA256  $TARBALL" | sha256sum -c --quiet - ||
  { echo "the kernel source $TARBALL doesn't match boot/versions.env's SHA-256" >&2; exit 1; }
# Only use a source tree extracted from this verified tarball.
if [ ! -e "$SRC/.asta-verified-$KERNEL_SHA256" ]; then
  echo "== extracting linux $KERNEL_VERSION"
  rm -rf "$SRC"
  tar -C "$WORK" --no-same-owner -xf "$TARBALL"
  touch "$SRC/.asta-verified-$KERNEL_SHA256"
fi

# Every program the initramfs takes must be built.
for b in $(sed -n 's|^file [^ ]* @BIN@/\([^ ]*\) .*|\1|p' "$BOOT/initramfs.list.in"); do
  [ -x "$BIN/$b" ] || { echo "missing $BIN/$b (build the workspace first)" >&2; exit 1; }
done
sed -e "s|@BIN@|$BIN|g" -e "s|@ROOTFS@|$BOOT/rootfs|g" -e "s|@VERSION@|$VERSION|g" "$BOOT/initramfs.list.in" > "$WORK/initramfs.list"

# Fragment = the committed config + the generated initramfs path.
frag=$WORK/kernel-fragment.config
cp "$BOOT/kernel.config" "$frag"
echo "CONFIG_INITRAMFS_SOURCE=\"$WORK/initramfs.list\"" >> "$frag"

echo "== configuring"
make -s -C "$SRC" O="$OBJ" tinyconfig >/dev/null
"$SRC/scripts/kconfig/merge_config.sh" -m -O "$OBJ" "$OBJ/.config" "$frag" >/dev/null
make -s -C "$SRC" O="$OBJ" olddefconfig >/dev/null

# Every requested option must have survived olddefconfig.
missing=0
while IFS= read -r line; do
  case "$line" in CONFIG_*=*) ;; *) continue ;; esac
  if ! grep -qxF "$line" "$OBJ/.config"; then
    echo "missing from final .config: $line" >&2
    missing=1
  fi
done < "$frag"
[ "$missing" = 0 ] || { echo "fix boot/kernel.config (an option's dependencies aren't met)" >&2; exit 1; }

echo "== building the kernel (minutes the first time)"
make -s -C "$SRC" O="$OBJ" -j"$(nproc)" bzImage
cp "$OBJ/arch/x86/boot/bzImage" "$OUT.new"
mv "$OUT.new" "$OUT"
echo "== $OUT ($(du -h "$OUT" | cut -f1))"
