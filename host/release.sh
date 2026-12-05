#!/usr/bin/env bash
# Put together what you publish, in out/release/, ready to upload anywhere:
#   asta.qcow2          the disk image (compressed qcow2; virt-manager imports it as is)
#   asta.iso            the live ISO (hybrid: CD or USB stick), if built
#   asta-src-REV.tar.gz Asta's own source at this commit (MIT; includes the
#                       Doom engine, GPL-2.0, in src/apps/doom/engine)
#   sources/            every upstream source tarball the images were built
#                       from (the seed's and the kernel's), checked against
#                       their pinned SHA-256: the GPL needs the matching
#                       source next to the binaries
#   SHA256SUMS, README.txt
# Nothing is uploaded: this only prepares the folder.
set -euo pipefail
umask 022
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=$ROOT/out
REL=$OUT/release
DL=$ROOT/build/dl
# shellcheck source=versions.env
. "$ROOT/host/versions.env"

[ -f "$OUT/asta.qcow2" ] || { echo "no out/asta.qcow2: run host/build.sh first" >&2; exit 1; }
if ! git -C "$ROOT" diff --quiet HEAD -- || [ -n "$(git -C "$ROOT" status --porcelain --untracked-files=no)" ]; then
  echo "the working tree has uncommitted changes: commit them, so the source matches what you publish" >&2
  exit 1
fi
rev=$(git -C "$ROOT" rev-parse --short=12 HEAD)

# The upstream sources: every file the seed's hash list names, and the kernel.
missing=()
declare -A want
while read -r sum file; do
  # Claude Code (Anthropic's, proprietary) is never shipped, so it isn't a source to publish.
  case "$file" in claude-*) continue ;; esac
  [ -n "$file" ] && want[$file]=$sum
done < "$ROOT/seed/sources.sha256"
want[linux-$KERNEL_VERSION.tar.xz]=$KERNEL_SHA256
for f in "${!want[@]}"; do
  [ -f "$DL/$f" ] || missing+=("$f")
done
if [ ${#missing[@]} -gt 0 ]; then
  echo "these sources aren't in build/dl, so the images can't be published with their source:" >&2
  printf '  %s\n' "${missing[@]}" >&2
  echo "(seed/build.sh and host/build-kernel.sh download them; seed/get.sh alone doesn't)" >&2
  exit 1
fi

rm -rf "$REL"
mkdir -p "$REL/sources"
echo "== checking and copying ${#want[@]} upstream sources"
for f in "${!want[@]}"; do
  echo "${want[$f]}  $DL/$f"
done | sha256sum --quiet -c -
for f in "${!want[@]}"; do cp "$DL/$f" "$REL/sources/"; done

echo "== disk image (build-image.sh already compresses it)"
cp "$OUT/asta.qcow2" "$REL/asta.qcow2"
if [ -f "$OUT/asta.iso" ]; then
  echo "== live ISO"
  cp "$OUT/asta.iso" "$REL/asta.iso"
fi
echo "== Asta's source at $rev"
git -C "$ROOT" archive --format=tar.gz --prefix="asta-$rev/" -o "$REL/asta-src-$rev.tar.gz" HEAD

cat > "$REL/README.txt" <<EOF
Asta $rev

asta.qcow2  The disk. In virt-manager: New VM > Import existing disk image,
            Generic Linux, 4 GB RAM; before starting, set the firmware to
            UEFI without Secure Boot. The coding agent starts on its screen.
asta.iso    The live ISO, for a CD or a USB stick (write it as is). Install
            with: asta install /dev/DISK
            (Neither image includes any coding agent: you choose one at first
            boot and it's downloaded then.)

Licences: Asta is MIT (LICENSE in the source). The images also contain other
people's software under its own licences, listed in THIRD_PARTY.md in the
source: GPL software among it. asta-src-$rev.tar.gz is Asta's own source
(including the Doom engine, GPL-2.0), and sources/ holds the exact upstream
source of everything else in the images, as built.

Check the downloads with: sha256sum -c SHA256SUMS
EOF
(cd "$REL" && find . -type f ! -name SHA256SUMS -printf '%P\n' | sort | xargs sha256sum > SHA256SUMS)
echo "== $REL ($(du -sh "$REL" | cut -f1)): upload the whole folder"
