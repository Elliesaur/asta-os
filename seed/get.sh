#!/usr/bin/env bash
# Download a prebuilt seed instead of building it (minutes instead of hours).
#
#   seed/get.sh                  from this fingerprint's GitHub release (for now)
#   seed/get.sh --from URL|DIR   from any folder made with `seed/cache.sh publish`
#
# Order of trust, and nothing is used before its step passes:
#   1. the manifest and its signature are small and size-capped;
#   2. the manifest's post-quantum signature (mldsa44-ed25519, checked by
#      OpenSSH's ssh-keygen against seed/allowed_signers) is good;
#   3. every manifest field matches a strict pattern (no shell evaluation of
#      anything it contains) and the fingerprint is this checkout's;
#   4. each part is size-capped while downloading and matches its SHA-256;
#   5. the archive unpacks into a staging folder that is then inspected: no
#      absolute or escaping symlinks, no setuid/setgid, no devices or FIFOs;
#   6. only then does it replace build/seed/root.
# Claude Code comes from Anthropic, checked against its pinned hash.
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
REPO=$(cd "$HERE/.." && pwd)
SEED=$REPO/build/seed
DL=$REPO/build/dl
NAMESPACE=asta-seed
SMALL=65536   # bytes allowed for the manifest and its signature
MAX_UNPACKED=$((8 * 1024 * 1024 * 1024))   # the seed is ~2 GB; refuse anything over 8 GiB

from=""
while [ $# -gt 0 ]; do
  case "$1" in
    --from) from=${2:?--from needs a URL or folder}; shift 2 ;;
    *) echo "unknown argument: $1 (usage: seed/get.sh [--from URL|DIR])" >&2; exit 2 ;;
  esac
done

fp=$("$HERE/cache.sh" fingerprint)
repo_slug=${ASTA_GITHUB_REPO:-Elliesaur/asta-os}
github_tag=""
if [ -z "$from" ]; then
  # Temporary default while the project is small: GitHub releases, newest 2 kept.
  github_tag="seed-${fp:0:16}"
  from="https://github.com/$repo_slug/releases/download/$github_tag"
else
  from="${from%/}/$fp"
fi

mkdir -p "$REPO/build" "$DL"
work=$(mktemp -d "$REPO/build/seed-get.XXXXXX")
trap 'rm -rf "$work"' EXIT

# The public repository needs no login. For a private fork (ASTA_GITHUB_REPO),
# release assets are fetched through GitHub's API with a token (GITHUB_TOKEN,
# or your gh login), always by curl so size caps apply.
github_token=${GITHUB_TOKEN:-}
if [ -n "$github_tag" ] && [ -z "$github_token" ] && command -v gh >/dev/null; then
  github_token=$(gh auth token 2>/dev/null || true)
fi

fetch() {  # fetch NAME MAX_BYTES
  local name=$1 max=$2
  if [ -n "$github_tag" ] && [ -n "$github_token" ]; then
    local id
    id=$(curl -fsSL --max-filesize 1048576 -H "Authorization: Bearer $github_token" \
           "https://api.github.com/repos/$repo_slug/releases/tags/$github_tag" |
         python3 -c 'import json,sys; n=sys.argv[1]; print(next((a["id"] for a in json.load(sys.stdin).get("assets",[]) if a.get("name")==n), ""))' "$name")
    [[ "$id" =~ ^[0-9]+$ ]] || return 1
    # curl doesn't send the token on to the storage host GitHub redirects to.
    curl -fsSL --retry 2 --max-filesize "$max" -H "Authorization: Bearer $github_token" \
      -H "Accept: application/octet-stream" -o "$work/$name" \
      "https://api.github.com/repos/$repo_slug/releases/assets/$id"
  else
    case "$from" in
      http://*|https://*) curl -fsSL --retry 2 --max-filesize "$max" -o "$work/$name" "$from/$name" ;;
      *) cp "$from/$name" "$work/$name" ;;
    esac
  fi
  local got; got=$(stat -c %s "$work/$name")
  [ "$got" -le "$max" ] || { echo "$name is larger than allowed ($got > $max bytes)" >&2; return 1; }
}

echo "== seed $fp from $from"
fetch manifest.txt "$SMALL" || { echo "no prebuilt seed for this fingerprint; build it with seed/build.sh" >&2; exit 1; }
fetch manifest.txt.sig "$SMALL"

if ! grep -q '^[^#[:space:]]' "$HERE/allowed_signers"; then
  echo "seed/allowed_signers has no publisher key yet, so nothing can be trusted (see that file)" >&2
  exit 1
fi
keygen=$("$HERE/host-keygen.sh")
"$keygen" -Y verify -f "$HERE/allowed_signers" -I asta-seed-publisher -n "$NAMESPACE" \
  -s "$work/manifest.txt.sig" < "$work/manifest.txt" >&2 ||
  { echo "BAD SIGNATURE: refusing this seed" >&2; exit 1; }

# Strict parsing of the signed manifest: fixed header, known line types, and
# every field checked against a pattern before it is used for anything.
[ "$(head -n1 "$work/manifest.txt")" = "asta-seed-manifest 1" ] || { echo "unknown manifest format" >&2; exit 1; }
grep -qx "fingerprint $fp" "$work/manifest.txt" || { echo "signed manifest is for a different fingerprint: refusing" >&2; exit 1; }
parts=() sums=() sizes=() packages=()
while IFS= read -r line; do
  case "$line" in
    "asta-seed-manifest 1"|"fingerprint $fp"|built\ *) ;;
    packages\ *)
      read -r -a packages <<< "${line#packages }" ;;
    part\ *)
      read -r _ name sum size extra <<< "$line"
      [[ "$name" =~ ^asta-seed\.tar\.zst\.part[0-9]{2}$ ]] || { echo "bad part name in manifest" >&2; exit 1; }
      [[ "$sum" =~ ^[0-9a-f]{64}$ ]] || { echo "bad checksum in manifest" >&2; exit 1; }
      [[ "$size" =~ ^[0-9]{1,11}$ ]] || { echo "bad size in manifest" >&2; exit 1; }
      [ -z "${extra:-}" ] || { echo "unexpected field in manifest" >&2; exit 1; }
      parts+=("$name") sums+=("$sum") sizes+=("$size") ;;
    *) echo "unexpected manifest line: refusing" >&2; exit 1 ;;
  esac
done < "$work/manifest.txt"
[ ${#parts[@]} -gt 0 ] || { echo "manifest lists no parts" >&2; exit 1; }
for p in "${packages[@]}"; do
  [[ "$p" =~ ^[a-z0-9_]+$ ]] || { echo "bad package name in manifest" >&2; exit 1; }
done

for i in "${!parts[@]}"; do
  echo "   downloading ${parts[$i]} ($(( ${sizes[$i]} / 1048576 )) MiB)"
  fetch "${parts[$i]}" "${sizes[$i]}"
  echo "${sums[$i]}  $work/${parts[$i]}" | sha256sum -c --quiet - || { echo "hash mismatch on ${parts[$i]}" >&2; exit 1; }
done

echo "== inspecting the archive"
# head stops reading at the cap, which makes zstd fail with SIGPIPE: so no
# pipefail here. A damaged archive is caught by the listing below.
unpacked=$(set +o pipefail; for name in "${parts[@]}"; do cat "$work/$name"; done | zstd -dc 2>/dev/null |
           head -c $((MAX_UNPACKED + 1)) | wc -c)
[[ "$unpacked" =~ ^[0-9]+$ ]] && [ "$unpacked" -le "$MAX_UNPACKED" ] || { echo "seed unpacks to more than 8 GiB: refusing" >&2; exit 1; }
# Refuse special files and setuid/setgid outright, before anything is extracted.
listing=$(for name in "${parts[@]}"; do cat "$work/$name"; done | zstd -dc | tar -tv --numeric-owner)
if printf '%s\n' "$listing" | awk '{m=$1} m ~ /^[bcps]/ || substr(m,4,1) ~ /[sS]/ || substr(m,7,1) ~ /[sS]/ {found=1} END {exit !found}'; then
  echo "seed contains a device, FIFO, socket or setuid/setgid entry: refusing" >&2
  exit 1
fi

echo "== unpacking into a staging folder and inspecting it"
stage=$work/stage
mkdir -p "$stage"
for name in "${parts[@]}"; do cat "$work/$name"; done | zstd -dc |
  tar -C "$stage" --no-same-owner --no-same-permissions -xf -
bad=$(find "$stage" \( -type b -o -type c -o -type p -o -type s -o -perm /6000 \) -print -quit)
[ -z "$bad" ] || { echo "seed contains a device, FIFO, socket or setuid/setgid file: refusing" >&2; exit 1; }
while IFS= read -r -d '' link; do
  target=$(readlink "$link")
  case "$target" in /*) echo "seed contains an absolute symlink: refusing" >&2; exit 1 ;; esac
  resolved=$(realpath -m "$(dirname "$link")/$target")
  case "$resolved/" in "$stage"/*) ;; *) echo "seed contains a symlink pointing outside it: refusing" >&2; exit 1 ;; esac
done < <(find "$stage" -type l -print0)
for d in usr usr/bin usr/lib usr/share; do
  [ -d "$stage/$d" ] && [ ! -L "$stage/$d" ] || { echo "seed lacks a real $d directory: refusing" >&2; exit 1; }
done

# Claude Code: straight from Anthropic, checked against the pinned hash.
read -r _ _ file url _ < <(awk '$1 == "claude"' "$HERE/sources.txt")
[ -s "$DL/$file" ] || curl -fsSL --retry 2 -o "$DL/$file" "$url"
(cd "$DL" && grep " $file\$" "$HERE/sources.sha256" | sha256sum -c --quiet -) ||
  { echo "Claude Code hash mismatch" >&2; exit 1; }
install -m 755 "$DL/$file" "$stage/usr/bin/claude"

echo "== installing into build/seed/root"
rm -rf "${SEED:?}/root" "${SEED:?}/stamps"
mkdir -p "$SEED/stamps"
mv "$stage" "$SEED/root"
for p in "${packages[@]}"; do touch "$SEED/stamps/$p"; done
echo "$fp" > "$SEED/stamps/.fingerprint"
echo "== seed ready (build/seed/root/usr); host/build-image.sh puts it on the disk"
