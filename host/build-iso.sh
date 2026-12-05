#!/usr/bin/env bash
# Build out/asta.iso: a live Asta that boots from CD (UEFI), runs from RAM,
# and installs itself onto an empty disk only when asked (asta install).
#   EFI boot image   the kernel (with its initramfs), as BOOTX64.EFI
#   asta/seed.sfs    the seed, squashfs (zstd); installed as is
#   asta/persist.sfs the starting /persist (generation 1)
set -euo pipefail
# Build output must not depend on the builder's umask (a common 0002 would make
# directories group-writable, which Asta refuses for the programs it runs as root).
umask 022
ROOT=$(cd "$(dirname "$0")/.." && pwd)
BUILD=$ROOT/build/iso
OUT=$ROOT/out
[ -f "$OUT/bzImage" ] || { echo "missing out/bzImage: run host/build-kernel.sh first" >&2; exit 1; }
[ -e "$ROOT/build/seed/stamps/perl" ] || { echo "the live ISO needs the seed (seed/build.sh or seed/get.sh)" >&2; exit 1; }
# make-persist.sh leaves read-only store directories: make them writable
# again first, or a non-root user can't delete them.
clean() { if [ -e "$BUILD" ]; then chmod -R u+w "$BUILD"; rm -rf "$BUILD"; fi; }
clean && mkdir -p "$BUILD/iso/asta" "$BUILD/persist"

squash() {  # squash SRC OUT [EXCLUDE...]: files root-owned (-all-root)
  local cmd=(mksquashfs "$1" "$2" -comp zstd -quiet -noappend -all-root)
  if [ $# -gt 2 ]; then cmd+=(-e "${@:3}"); fi
  "${cmd[@]}" >/dev/null
}

echo "== seed image"
chmod -R go-w "$ROOT/build/seed/root/usr"   # whatever umask it was built under
mkdir -p "$ROOT/build/seed/root/usr/share/asta"
install -m 755 "$ROOT/seed/smoke.sh" "$ROOT/build/seed/root/usr/share/asta/seed-smoke.sh"
[ -s "$ROOT/build/seed/stamps/.fingerprint" ] && install -m 644 "$ROOT/build/seed/stamps/.fingerprint" "$ROOT/build/seed/root/usr/share/asta/seed-fingerprint"
if [ ! -s "$ROOT/build/seed/root/usr/share/licenses/README" ]; then
  python3 "$ROOT/host/licenses.py" "$ROOT/build/seed/root/usr/share/licenses" ||
    { echo "the seed has no licence texts, and they can't be collected: seed/fetch.sh downloads the sources" >&2; exit 1; }
fi
# Claude Code is proprietary: never in Asta's images (it's downloaded at first boot).
squash "$ROOT/build/seed/root/usr" "$BUILD/iso/asta/seed.sfs" bin/claude
echo "== starting /persist"
"$ROOT/host/make-persist.sh" "$BUILD/persist"
squash "$BUILD/persist" "$BUILD/iso/asta/persist.sfs"
cp "$OUT/bzImage" "$BUILD/iso/asta/BOOTX64.EFI"
cp "$ROOT/build/bin/astaboot.efi" "$BUILD/iso/asta/astaboot.efi"   # for installed disks

echo "== EFI boot image"
# AstaBoot first, as on an installed disk; the marker EFI/asta/live makes it
# boot the kernel with asta.live=1, so init picks the ISO over an installed disk.
size_kb=$(( ($(stat -c %s "$OUT/bzImage") + $(stat -c %s "$ROOT/build/bin/astaboot.efi")) / 1024 + 2048 ))
mkfs.vfat -C -n ASTA-EFI "$BUILD/efiboot.img" "$size_kb" >/dev/null
mmd -i "$BUILD/efiboot.img" ::/EFI ::/EFI/BOOT ::/EFI/asta
mcopy -i "$BUILD/efiboot.img" "$ROOT/build/bin/astaboot.efi" ::/EFI/BOOT/BOOTX64.EFI
mcopy -i "$BUILD/efiboot.img" "$OUT/bzImage" ::/EFI/asta/linux.efi
echo "Asta live ISO: AstaBoot boots the kernel with asta.live=1" > "$BUILD/live-marker"
mcopy -i "$BUILD/efiboot.img" "$BUILD/live-marker" ::/EFI/asta/live

echo "== ISO"
# A hybrid image: a CD (El Torito, UEFI) and, written to a USB stick as is
# (dd, or any image writer), a disk whose GPT has the EFI partition. Either
# way the volume label ASTA_LIVE is how init finds it.
xorriso -as mkisofs -quiet -R -J -V ASTA_LIVE -o "$OUT/asta.iso" \
  -partition_offset 16 \
  -append_partition 2 C12A7328-F81F-11D2-BA4B-00A0C93EC93B "$BUILD/efiboot.img" \
  -appended_part_as_gpt \
  -e --interval:appended_partition_2:all:: -no-emul-boot \
  "$BUILD/iso"
clean
echo "== out/asta.iso ($(du -h "$OUT/asta.iso" | cut -f1))"
