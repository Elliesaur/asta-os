#!/usr/bin/env bash
# Package, sign and publish a built seed, so other machines skip the build.
#
#   seed/cache.sh fingerprint        print this checkout's seed fingerprint
#   seed/cache.sh pack               build/seed/dist/<fp>/: seed tarball + manifest
#   seed/cache.sh sign KEY           sign the manifest (post-quantum mldsa44-ed25519 key)
#   seed/cache.sh publish DIR        copy dist/<fp>/ into DIR (any folder a web server serves)
#   seed/cache.sh publish-sources    the matching upstream sources: GitHub release sources-<fp16>
#   seed/cache.sh publish-github     one GitHub release for this fingerprint (and its sources); keeps the last 2
#
# The fingerprint is a hash of everything that decides the seed's contents:
# the source list and pinned hashes, the build script and the kernel version (headers).
# Same fingerprint, same seed, so nobody needs to build it twice.
#
# Claude Code is not in the artifact: it's Anthropic's binary, so get.sh
# downloads it from Anthropic by its pinned hash instead of us redistributing it.
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
REPO=$(cd "$HERE/.." && pwd)
SEED=$REPO/build/seed
DIST=$SEED/dist
NAMESPACE=asta-seed
PART_SIZE=1900M   # GitHub allows 2 GiB per release asset

fingerprint() {
  cat "$HERE/sources.txt" "$HERE/sources.sha256" "$HERE/build.sh" "$REPO/host/versions.env" | sha256sum | cut -d' ' -f1
}

keygen() {  # an ssh-keygen that knows mldsa44-ed25519
  "$HERE/host-keygen.sh"
}

cmd=${1:-}
case "$cmd" in
  fingerprint)
    fingerprint
    ;;

  pack)
    fp=$(fingerprint)
    [ -e "$SEED/stamps/perl" ] || { echo "the seed isn't fully built yet (seed/build.sh)" >&2; exit 1; }
    # Only a tree built from exactly these recipes may be signed under this fingerprint.
    [ "$(cat "$SEED/stamps/.fingerprint" 2>/dev/null)" = "$fp" ] ||
      { echo "build/seed was built from different recipes; run seed/build.sh --clean first" >&2; exit 1; }
    out=$DIST/$fp
    rm -rf "$out" && mkdir -p "$out"
    # Licence texts go with the binaries (from the pinned sources in build/dl).
    rm -rf "$SEED/root/usr/share/licenses"
    python3 "$REPO/host/licenses.py" "$SEED/root/usr/share/licenses"
    echo "== packing seed $fp"
    entries=()
    for e in usr bin sbin lib lib64; do [ -e "$SEED/root/$e" ] || [ -L "$SEED/root/$e" ] && entries+=("./$e"); done
    # Not packed: Claude Code (Anthropic's binary) and the smoke test (added per image).
    tar -C "$SEED/root" --exclude=./usr/bin/claude --exclude=./usr/share/asta/seed-smoke.sh \
        --numeric-owner --owner=0 --group=0 \
        -cf - "${entries[@]}" \
      | zstd -q -T0 -12 > "$out/asta-seed.tar.zst"
    (cd "$out" && split -b "$PART_SIZE" -d -a 2 asta-seed.tar.zst asta-seed.tar.zst.part && rm asta-seed.tar.zst)
    {
      echo "asta-seed-manifest 1"
      echo "fingerprint $fp"
      echo "built $(date -u +%Y-%m-%dT%H:%M:%SZ)"
      echo "packages $(ls "$SEED/stamps" | tr '\n' ' ')"   # ls skips .fingerprint
      (cd "$out" && for f in asta-seed.tar.zst.part*; do echo "part $f $(sha256sum "$f" | cut -d' ' -f1) $(stat -c %s "$f")"; done)
    } > "$out/manifest.txt"
    echo "== $out ($(du -sh "$out" | cut -f1)); next: seed/cache.sh sign KEY"
    ;;

  sign)
    key=${2:?usage: seed/cache.sh sign PRIVATE_KEY}
    fp=$(fingerprint)
    out=$DIST/$fp
    [ -f "$out/manifest.txt" ] || { echo "run seed/cache.sh pack first" >&2; exit 1; }
    "$(keygen)" -Y sign -n "$NAMESPACE" -f "$key" "$out/manifest.txt"
    echo "== signed $out/manifest.txt.sig"
    ;;

  publish)
    dir=${2:?usage: seed/cache.sh publish DIR}
    fp=$(fingerprint)
    [ -f "$DIST/$fp/manifest.txt.sig" ] || { echo "pack and sign first" >&2; exit 1; }
    mkdir -p "$dir/$fp"
    cp "$DIST/$fp"/* "$dir/$fp/"
    echo "== published to $dir/$fp (serve $dir over HTTPS, then: seed/get.sh --from https://.../)"
    ;;

  publish-sources)
    # The corresponding source of the seed's (and the kernel's) binaries, as
    # the GPL asks: one GitHub release per fingerprint, sources-<fp16>, kept
    # as long as the seed release (and update releases built on it).
    fp=$(fingerprint)
    repo=${ASTA_GITHUB_REPO:-Elliesaur/asta-os}
    tag=sources-${fp:0:16}
    if gh release view "$tag" --repo "$repo" >/dev/null 2>&1; then echo "== $tag is already published"; exit 0; fi
    # shellcheck source=../host/versions.env
    . "$REPO/host/versions.env"
    stage=$(mktemp -d)
    trap 'rm -rf "$stage"' EXIT
    while read -r sum file; do
      [ -n "$file" ] || continue
      case "$file" in claude-*) continue ;; esac   # Claude Code: Anthropic's, never shipped
      [ -f "$REPO/build/dl/$file" ] || { echo "build/dl/$file is missing: seed/fetch.sh" >&2; exit 1; }
      ln "$REPO/build/dl/$file" "$stage/$file" 2>/dev/null || cp "$REPO/build/dl/$file" "$stage/$file"
      echo "$sum  $file"
    done < "$HERE/sources.sha256" > "$stage/SHA256SUMS"
    kernel=linux-$KERNEL_VERSION.tar.xz
    [ -f "$REPO/build/dl/$kernel" ] || { echo "build/dl/$kernel is missing: host/build-kernel.sh fetches it" >&2; exit 1; }
    cp "$REPO/build/dl/$kernel" "$stage/$kernel"
    echo "$KERNEL_SHA256  $kernel" >> "$stage/SHA256SUMS"
    (cd "$stage" && sha256sum --quiet -c SHA256SUMS)
    id=$(gh api "repos/$repo/releases" -f tag_name="$tag" -f name="Asta seed sources $tag" \
          -f body="The upstream source of everything in seed ${fp:0:16} (Asta's /usr) and of the kernel in the boot images built on it, exactly as built: the GPL's corresponding source. Asta's own source is this repository." --jq .id)
    for f in "$stage"/*; do
      gh api -X POST "https://uploads.github.com/repos/$repo/releases/$id/assets?name=$(basename "$f")" \
        -H "Content-Type: application/octet-stream" --input "$f" --jq .name
    done
    echo "== https://github.com/$repo/releases/tag/$tag"
    ;;

  publish-github)
    fp=$(fingerprint)
    out=$DIST/$fp
    [ -f "$out/manifest.txt.sig" ] || { echo "pack and sign first" >&2; exit 1; }
    repo=${ASTA_GITHUB_REPO:-Elliesaur/asta-os}
    tag=seed-${fp:0:16}
    read -r -p "Create GitHub release $tag on $repo and delete all but the newest 2 seed releases? [y/N] " ok
    [ "$ok" = y ] || exit 1
    # Its source first: a seed is never published without it.
    "$0" publish-sources
    id=$(gh api "repos/$repo/releases" -f tag_name="$tag" -f name="Asta seed $tag" \
          -f body="Seed fingerprint $fp. Verify with seed/get.sh. Licences: /usr/share/licenses in the seed; source: release sources-${fp:0:16}." --jq .id)
    for f in "$out"/*; do
      gh api -X POST "https://uploads.github.com/repos/$repo/releases/$id/assets?name=$(basename "$f")" \
        -H "Content-Type: application/octet-stream" --input "$f" --jq .name
    done
    # Keep GitHub tidy: only the two newest seed releases stay.
    gh api "repos/$repo/releases?per_page=100" --jq '[.[] | select(.tag_name | startswith("seed-"))] | sort_by(.created_at) | reverse | .[2:] | .[] | "\(.id) \(.tag_name)"' |
      while read -r old_id old_tag; do
        gh api -X DELETE "repos/$repo/releases/$old_id" && gh api -X DELETE "repos/$repo/git/refs/tags/$old_tag" || true
        echo "   removed old release $old_tag"
        # Its sources go with it, unless an update release still names that seed.
        src_tag=sources-${old_tag#seed-}
        if ! gh release list --repo "$repo" --limit 100 --json body --jq '.[].body' | grep -q "seed ${old_tag#seed-}"; then
          src_id=$(gh api "repos/$repo/releases/tags/$src_tag" --jq .id 2>/dev/null || true)
          if [ -n "$src_id" ]; then
            gh api -X DELETE "repos/$repo/releases/$src_id" && gh api -X DELETE "repos/$repo/git/refs/tags/$src_tag" || true
            echo "   removed $src_tag"
          fi
        fi
      done
    echo "== https://github.com/$repo/releases/tag/$tag"
    ;;

  *)
    sed -n '2,16p' "$0" | sed 's/^# \{0,1\}//'
    exit 1
    ;;
esac
