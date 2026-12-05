#!/usr/bin/env bash
# Fill DIR with Asta's starting /persist: generation 1 (the source as a git
# repository, the programs this build made in the store), and empty homes.
# Used for the qcow2's root partition and the live ISO's persist.sfs.
set -euo pipefail
# Build output must not depend on the builder's umask (a common 0002 would make
# directories group-writable, which Asta refuses for the programs it runs as root).
umask 022
ROOT=$(cd "$(dirname "$0")/.." && pwd)
P=${1:?usage: make-persist.sh DIR}
mkdir -p "$P"
mkdir -p "$P/src" "$P/store" "$P/generations/1/bin" "$P/var/log"
"$ROOT/host/src-tree.sh" | tar -C "$P/src" -xf -
git -C "$P/src" init -q -b main
git -C "$P/src" -c user.name=asta -c user.email=asta@localhost add -A
git -C "$P/src" -c user.name=asta -c user.email=asta@localhost commit -q -m "generation 1: the factory image"
git -C "$P/src" tag gen-1
# The vendor branch: Asta's own source as released. asta upgrade adds each
# new release on top of it and merges that into main, so this install's own
# commits (and its agent's) are kept.
git -C "$P/src" update-ref refs/asta/upstream HEAD
commit=$(git -C "$P/src" rev-parse --short HEAD)
: > "$P/generations/1/manifest"
grep '^component ' "$ROOT/src/system.spec" | while read -r _ name _pkg bin; do
  hash=$(sha256sum "$ROOT/build/bin/$bin" | cut -c1-16)
  store=$P/store/$hash-$name
  mkdir -p "$store/bin"
  install -m 555 "$ROOT/build/bin/$bin" "$store/bin/$bin"
  chmod 555 "$store/bin"
  echo "$bin /persist/store/$hash-$name" >> "$P/generations/1/manifest"
  ln -s "/persist/store/$hash-$name/bin/$bin" "$P/generations/1/bin/$bin"
done
cp "$ROOT/src/system.spec" "$P/generations/1/spec"
echo "the factory image" > "$P/generations/1/message"
echo "$commit" > "$P/generations/1/commit"
# The seed it was built with (gen rebuilds everything under another seed).
if [ -s "$ROOT/build/seed/stamps/.fingerprint" ]; then cp "$ROOT/build/seed/stamps/.fingerprint" "$P/generations/1/seed"; fi
echo confirmed > "$P/generations/1/status"
date +%s > "$P/generations/1/created"
ln -s generations/1 "$P/current"
ln -s generations/1 "$P/release"
# Nothing in /persist is group- or world-writable, whatever the source tree had.
chmod -R go-w "$P"
