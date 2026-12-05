#!/usr/bin/env bash
# Assemble out/asta.qcow2: the installed-disk layout, ready to boot under OVMF.
#   partition 1  boot (FAT32, EFI)  512 MiB  EFI/BOOT/BOOTX64.EFI = AstaBoot, EFI/asta/linux.efi = out/bzImage
#   partition 2  seed (ext4)        sized to fit, mounted read-only on /usr
#                (only once seed/build.sh has finished)
#   partition 3  root (ext4)          4 GiB  mounted on /persist by init (homes, settings);
#                last on a 40 GiB (sparse) disk, so Asta grows it to fill the disk at boot
# Needs no root: mkfs.ext4 runs in a user namespace so files land owned by root.
set -euo pipefail
# Build output must not depend on the builder's umask (a common 0002 would make
# directories group-writable, which Asta refuses for the programs it runs as root).
umask 022
ROOT=$(cd "$(dirname "$0")/.." && pwd)
BUILD=$ROOT/build/image
OUT=$ROOT/out
[ -f "$OUT/bzImage" ] || { echo "missing out/bzImage: run host/build-kernel.sh first" >&2; exit 1; }
# make-persist.sh leaves read-only store directories: make them writable
# again first, or a non-root user can't delete them.
clean() { if [ -e "$BUILD" ]; then chmod -R u+w "$BUILD"; rm -rf "$BUILD"; fi; }
clean && mkdir -p "$BUILD/rootfs/asta"

BOOT_MIB=512
ROOT_MIB=4096
# The disk's size: room to grow into. The root partition is last, and Asta
# grows it to fill the disk at boot (asta disk grow), so a bigger disk, or one
# made bigger later in virt-manager, is used without anything to do. qcow2 is
# sparse: the unused space costs nothing.
DISK_GIB=${ASTA_DISK_GIB:-40}
SECTOR=512
boot_start=2048                                  # 1 MiB
boot_sectors=$((BOOT_MIB * 2048))
SEED_TREE=$ROOT/build/seed/root/usr
SEED_MIB=0
if [ -e "$ROOT/build/seed/stamps/perl" ] && [ -d "$SEED_TREE/bin" ]; then
  # A seed built (or unpacked) under umask 0002 has group-writable files and
  # directories: nothing on /usr should be writable by anyone but root.
  chmod -R go-w "$SEED_TREE"
  mkdir -p "$SEED_TREE/share/asta"
  install -m 755 "$ROOT/seed/smoke.sh" "$SEED_TREE/share/asta/seed-smoke.sh"
  # Which seed this is (init compares it with the boot image's, which names
  # this checkout's fingerprint: they must be the same seed).
  have_fp=$(cat "$ROOT/build/seed/stamps/.fingerprint" 2>/dev/null || true)
  want_fp=$("$ROOT/seed/cache.sh" fingerprint)
  if [ "$have_fp" != "$want_fp" ] && [ "${ASTA_ALLOW_OTHER_SEED:-}" != 1 ]; then
    echo "build/seed is seed ${have_fp:0:16}, but this checkout's recipes make ${want_fp:0:16}:" >&2
    echo "  seed/get.sh (or seed/build.sh) first; ASTA_ALLOW_OTHER_SEED=1 to build anyway (local tests only)" >&2
    exit 1
  fi
  [ -z "$have_fp" ] || echo "$have_fp" > "$SEED_TREE/share/asta/seed-fingerprint"
  # Licence texts with the binaries: seeds packed by seed/cache.sh have them;
  # otherwise collect them from the pinned sources (build/dl).
  if [ ! -s "$SEED_TREE/share/licenses/README" ]; then
    python3 "$ROOT/host/licenses.py" "$SEED_TREE/share/licenses" ||
      { echo "the seed has no licence texts, and they can't be collected: seed/fetch.sh downloads the sources" >&2; exit 1; }
  fi
  SEED_MIB=$(( $(du -sm "$SEED_TREE" | cut -f1) * 5 / 4 + 256 ))
fi
seed_start=$((boot_start + boot_sectors))
seed_sectors=$((SEED_MIB * 2048))
root_start=$((seed_start + seed_sectors))
root_sectors=$((ROOT_MIB * 2048))
total_sectors=$((root_start + root_sectors + 2048))   # room for the backup GPT
disk_sectors=$((DISK_GIB * 1024 * 1024 * 2))
[ "$disk_sectors" -gt "$total_sectors" ] && total_sectors=$disk_sectors

# Boot partition
mkfs.vfat -C -F 32 -n ASTA-BOOT "$BUILD/boot.img" $((BOOT_MIB * 1024)) >/dev/null
mmd -i "$BUILD/boot.img" ::/EFI ::/EFI/BOOT ::/EFI/asta
# AstaBoot is what the firmware starts; it boots the kernel with the generation chosen.
mcopy -i "$BUILD/boot.img" "$ROOT/build/bin/astaboot.efi" ::/EFI/BOOT/BOOTX64.EFI
mcopy -i "$BUILD/boot.img" "$OUT/bzImage" ::/EFI/asta/linux.efi
printf 'current\t1\n1\tconfirmed\tthe factory image\n' > "$BUILD/generations.txt"
mcopy -i "$BUILD/boot.img" "$BUILD/generations.txt" ::/EFI/asta/generations.txt

# Root partition: settings the agent reads, plus room for later milestones
cat > "$BUILD/rootfs/asta/agent.toml" <<'TOML'
# Asta native agent settings. Change the model here, or with /model in the agent.
model = "amazon/ergo-1.0"
TOML
cat > "$BUILD/rootfs/README" <<'TXT'
Asta root partition. Mounted on /persist: homes (/root, /home), settings, and
self-editing: src/ (the OS source, in git), store/, generations/, current.
TXT

"$ROOT/host/make-persist.sh" "$BUILD/rootfs"
truncate -s "${ROOT_MIB}M" "$BUILD/root.img"
mkext4=(mkfs.ext4 -q -F -L asta-root -d "$BUILD/rootfs" "$BUILD/root.img")
if [ "$(id -u)" = 0 ]; then "${mkext4[@]}"; else unshare -r "${mkext4[@]}"; fi

# Seed partition
if [ "$SEED_MIB" -gt 0 ]; then
  truncate -s "${SEED_MIB}M" "$BUILD/seed.img"
  mkseed=(mkfs.ext4 -q -F -L asta-seed -d "$SEED_TREE" "$BUILD/seed.img")
  # Claude Code is proprietary: never in Asta's images. Asta downloads the
  # coding agent the person picks at first boot (src/boot/rootfs/etc/asta/agents.conf).
  held=""
  if [ -e "$SEED_TREE/bin/claude" ]; then
    held="$BUILD/claude.held"
    mv "$SEED_TREE/bin/claude" "$held"
    trap 'mv "$held" "$SEED_TREE/bin/claude"' EXIT
  fi
  if [ "$(id -u)" = 0 ]; then "${mkseed[@]}"; else unshare -r "${mkseed[@]}"; fi
  if [ -n "$held" ]; then mv "$held" "$SEED_TREE/bin/claude"; trap - EXIT; fi
fi

# Whole disk
truncate -s $((total_sectors * SECTOR)) "$BUILD/disk.raw"
sfdisk -q "$BUILD/disk.raw" <<SFDISK
label: gpt
start=$boot_start, size=$boot_sectors, type=C12A7328-F81F-11D2-BA4B-00A0C93EC93B, name="asta-boot"
$( [ "$SEED_MIB" -gt 0 ] && echo "start=$seed_start, size=$seed_sectors, type=0FC63DAF-8483-4772-8E79-3D69D8477DE4, name=\"asta-seed\"" )
start=$root_start, size=$root_sectors, type=0FC63DAF-8483-4772-8E79-3D69D8477DE4, name="asta-root"
SFDISK
dd if="$BUILD/boot.img" of="$BUILD/disk.raw" bs=$SECTOR seek=$boot_start conv=notrunc,sparse status=none
dd if="$BUILD/root.img" of="$BUILD/disk.raw" bs=4M seek=$((root_start * SECTOR)) oflag=seek_bytes conv=notrunc,sparse status=none
if [ "$SEED_MIB" -gt 0 ]; then
  dd if="$BUILD/seed.img" of="$BUILD/disk.raw" bs=4M seek=$((seed_start * SECTOR)) oflag=seek_bytes conv=notrunc,sparse status=none
fi

qemu-img convert -c -f raw -O qcow2 "$BUILD/disk.raw" "$OUT/asta.qcow2"
# Where the root partition sits, so `asta.py run` can carry a user's /persist
# over to a freshly built image.
printf '{"root_offset": %d, "root_bytes": %d}\n' $((root_start * SECTOR)) $((root_sectors * SECTOR)) > "$OUT/asta.layout.json"
rm -f "$OUT/asta-vars.fd"   # fresh UEFI variables to go with the fresh disk
clean
echo "== out/asta.qcow2 ($(du -h "$OUT/asta.qcow2" | cut -f1)$( [ "$SEED_MIB" -gt 0 ] && echo ", with a ${SEED_MIB} MiB seed partition"))"
