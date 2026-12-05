#!/usr/bin/env bash
# Asta updates: what `asta upgrade` installs on a running Asta.
#
#   host/update-bundle.sh make          out/update/: the bundle for this build
#   host/update-bundle.sh sign KEY      sign its manifest (the publisher's mldsa44-ed25519 key)
#   host/update-bundle.sh publish       a GitHub release asta-update-vN (keeps the newest 3)
#
# The bundle (every file named in the signed manifest with its size and SHA-256):
#   manifest.txt, manifest.txt.sig
#   src.tar.zst   the system source, exactly as an install's /src has it (host/src-tree.sh)
#   linux.efi     the boot image: kernel, init and the trusted core (out/bzImage)
# The seed isn't in it: an update built for another seed (its manifest's seed
# line) makes asta upgrade fetch that seed's signed release too (seed-<fp16>,
# from seed/cache.sh publish-github; with --from DIR, from DIR/seed/). Publish
# the seed first.
#
# For tests only: make --test-bump N adds N to the version and a marker file
# to the source, so one build can stand for "the next release"; --test-seed FP
# names another seed, --test-image FILE uses another boot image.
set -euo pipefail
umask 022
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${ASTA_UPDATE_OUT:-$ROOT/out/update}
NAMESPACE=asta-update

cmd=${1:-}
case $cmd in
  make)
    bump=0 test_seed="" image=$ROOT/out/bzImage
    shift
    while [ $# -gt 0 ]; do
      case "$1" in
        --test-bump) bump=${2:?--test-bump needs a number}; shift 2 ;;
        --test-seed) test_seed=${2:?--test-seed needs a fingerprint}; shift 2 ;;
        --test-image) image=${2:?--test-image needs a file}; shift 2 ;;
        *) echo "unknown option $1" >&2; exit 2 ;;
      esac
    done
    [ -f "$image" ] || { echo "no $image: run host/build.sh first" >&2; exit 1; }
    # The boot image must be this checkout's build (its version is inside it).
    want=$("$ROOT/host/version.sh")
    have=$(cat "$ROOT/build/version" 2>/dev/null || true)
    if [ "$image" = "$ROOT/out/bzImage" ] && [ "$want" != "$have" ]; then
      echo "out/bzImage was built from another commit than this checkout: run host/build-kernel.sh" >&2
      exit 1
    fi
    if [ -n "$test_seed" ]; then
      want=$(sed "s/^seed .*/seed $test_seed/" <<<"$want")
    elif [ "$(cat "$ROOT/build/seed/stamps/.fingerprint" 2>/dev/null)" != "$(sed -n 's/^seed //p' <<<"$want")" ] && [ "${ASTA_ALLOW_OTHER_SEED:-}" != 1 ]; then
      # A release must be built with the seed it names (installs fetch that one).
      echo "build/seed isn't this checkout's seed: seed/get.sh (or seed/build.sh), then host/build.sh" >&2
      exit 1
    fi
    rm -rf "$OUT"
    mkdir -p "$OUT"
    work=$(mktemp -d)
    trap 'rm -rf "$work"' EXIT
    "$ROOT/host/src-tree.sh" > "$work/src.tar"
    if [ "$bump" != 0 ]; then
      mkdir -p "$work/extra"
      echo "an update made by host/update-bundle.sh make --test-bump $bump" > "$work/extra/UPGRADE-TEST"
      tar -C "$work/extra" --owner=0 --group=0 --numeric-owner -rf "$work/src.tar" ./UPGRADE-TEST
    fi
    zstd -q -19 -T0 "$work/src.tar" -o "$OUT/src.tar.zst"
    cp "$image" "$OUT/linux.efi"
    version=$(sed -n 's/^version //p' <<<"$want")
    version=$((version + bump))
    {
      echo "asta-update-manifest 1"
      echo "version $version"
      sed -n 's/^\(commit\|seed\) /&/p' <<<"$want"
      for f in src.tar.zst linux.efi; do
        echo "file $f $(stat -c %s "$OUT/$f") $(sha256sum "$OUT/$f" | cut -d' ' -f1)"
      done
    } > "$OUT/manifest.txt"
    echo "== $OUT: version $version ($(du -sh "$OUT" | cut -f1)); next: host/update-bundle.sh sign KEY"
    ;;
  sign)
    key=${2:?usage: host/update-bundle.sh sign PRIVATE_KEY}
    [ -f "$OUT/manifest.txt" ] || { echo "make it first" >&2; exit 1; }
    rm -f "$OUT/manifest.txt.sig"
    "$("$ROOT/seed/host-keygen.sh")" -Y sign -n "$NAMESPACE" -f "$key" "$OUT/manifest.txt"
    echo "== signed $OUT/manifest.txt.sig"
    ;;
  publish)
    [ -f "$OUT/manifest.txt.sig" ] || { echo "make and sign it first" >&2; exit 1; }
    version=$(sed -n 's/^version //p' "$OUT/manifest.txt")
    tag=asta-update-v$version
    repo=${ASTA_GITHUB_REPO:-Elliesaur/asta-os}
    # Its seed must be published already (asta upgrade fetches it from there).
    seed=$(sed -n 's/^seed //p' "$OUT/manifest.txt")
    gh release view "seed-${seed:0:16}" --repo "$repo" >/dev/null 2>&1 ||
      { echo "seed release seed-${seed:0:16} isn't on $repo: publish the seed first (seed/cache.sh publish-github)" >&2; exit 1; }
    # The kernel in linux.efi is GPL: its source (and the seed's) must be published too.
    gh release view "sources-${seed:0:16}" --repo "$repo" >/dev/null 2>&1 ||
      { echo "sources-${seed:0:16} isn't on $repo: seed/cache.sh publish-sources" >&2; exit 1; }
    gh release create "$tag" --repo "$repo" --title "Asta update $version" \
      --notes "Install on a running Asta with: asta upgrade. Built on seed ${seed:0:16}. Source: this repository at its commit (src.tar.zst is it as installed); the kernel's and the seed's upstream source: release sources-${seed:0:16}. Licences: /asta/licenses and /usr/share/licenses on an install." \
      "$OUT/manifest.txt" "$OUT/manifest.txt.sig" "$OUT/src.tar.zst" "$OUT/linux.efi"
    # Keep the newest 3 updates (GitHub releases aren't an archive).
    gh release list --repo "$repo" --limit 100 --json tagName --jq '.[].tagName' |
      grep '^asta-update-v[0-9]*$' | sort -t v -k2 -n -r | tail -n +4 |
      while read -r old; do gh release delete "$old" --repo "$repo" --yes --cleanup-tag; done
    echo "== published $tag"
    ;;
  *)
    echo "usage: host/update-bundle.sh make [--test-bump N] [--test-seed FP] [--test-image FILE] | sign KEY | publish" >&2
    exit 2
    ;;
esac
