#!/usr/bin/env bash
# Download every seed source into build/dl and check it against sources.sha256.
#   fetch.sh          download missing files, verify all hashes and signatures
#   fetch.sh --pin    (maintainers) record hashes of the downloaded files
#
# The hash pins exactly which file is built. Where upstream signs its releases
# (seed/signatures.txt), the signature is checked too, against that signer's key
# kept in seed/keys: it says the pinned file is the one upstream released. The
# signatures are in seed/sigs. A check that passed is remembered in
# build/dl/sig, by the file's hash.
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
DL=$(cd "$HERE/.." && pwd)/build/dl
mkdir -p "$DL"
pin=${1:-}
fails=0

# Regional mirrors (seed/mirrors.txt), tried before a source's own URL.
mirrors=()
if [ "${ASTA_MIRRORS:-on}" != off ] && [ -f "$HERE/mirrors.txt" ]; then
  while read -r orig dest; do
    [ -z "${orig:-}" ] || [ "${orig:0:1}" = "#" ] && continue
    [[ "$dest" =~ ^https:// ]] || { echo "mirrors.txt: mirrors must be https" >&2; exit 1; }
    mirrors+=("$orig $dest")
  done < "$HERE/mirrors.txt"
fi
[ ${#mirrors[@]} = 0 ] || echo "== mirrors from seed/mirrors.txt are tried first (the defaults are in Australia): edit that file for your region, or set ASTA_MIRRORS=off" >&2
mirrored() {  # mirrored URL: print the mirror URL for it, if there is one
  local m
  for m in "${mirrors[@]}"; do
    case "$1" in "${m%% *}"*) echo "${m#* }${1#"${m%% *}"}"; return ;; esac
  done
}

while read -r name version file url mirror; do
  [ -z "${name:-}" ] || [ "${name:0:1}" = "#" ] && continue
  if [ ! -s "$DL/$file" ]; then
    ok=0
    for u in $(mirrored "$url") "$url" ${mirror:-}; do
      if curl -fsSL --retry 2 --connect-timeout 20 -o "$DL/$file.part" "$u"; then
        # A mirror (or anyone) serving the wrong bytes: try the next source.
        want=$(awk -v f="$file" '$2 == f {print $1}' "$HERE/sources.sha256")
        if [ "$pin" = "--pin" ] || [ "$(sha256sum < "$DL/$file.part" | cut -d' ' -f1)" = "$want" ]; then
          ok=1; break
        fi
        echo "  ($name: $u served a file that doesn't match its pinned hash; trying the next source)" >&2
      else
        echo "  ($name: $u failed, trying the next source)" >&2
      fi
      rm -f "$DL/$file.part"
    done
    if [ $ok = 1 ]; then mv "$DL/$file.part" "$DL/$file"; else echo "FAILED to download $name" >&2; fails=1; continue; fi
  fi
done < "$HERE/sources.txt"
# The upstream signature of one source (kept in seed/sigs, so nothing is
# downloaded), checked with only that signer's key in a throwaway keyring. The
# signature must be good and made by the pinned key; a key that has since
# expired is accepted, a revoked one isn't.
signature() {
  local name=$1 file=$2 how=$3 key=$4 sig status
  mkdir -p "$DL/sig"
  if [ "$how" = tar-sign ]; then sig=$HERE/sigs/$file.sign; else sig=$HERE/sigs/$file.$how; fi
  local seen="$DL/sig/$file.ok" want
  want="$(sha256sum < "$DL/$file" | cut -d' ' -f1) $key $(sha256sum < "$sig" 2>/dev/null | cut -d' ' -f1)"
  [ "$(cat "$seen" 2>/dev/null)" = "$want" ] && return 0
  [ -f "$HERE/keys/$key.asc" ] || { echo "$name: seed/keys/$key.asc is missing" >&2; return 1; }
  [ -s "$sig" ] || { echo "$name: its signature is missing from seed/sigs" >&2; return 1; }
  local home
  home=$(mktemp -d)
  chmod 700 "$home"
  gpg --homedir "$home" --batch -q --import "$HERE/keys/$key.asc" 2>/dev/null
  if [ "$how" = tar-sign ]; then
    status=$(xz -dc "$DL/$file" | gpg --homedir "$home" --batch --status-fd 1 --verify "$sig" - 2>/dev/null || true)
  else
    status=$(gpg --homedir "$home" --batch --status-fd 1 --verify "$sig" "$DL/$file" 2>/dev/null || true)
  fi
  rm -rf "$home"
  # VALIDSIG's last field is the primary key that owns the signing key.
  if grep -q "^\[GNUPG:\] VALIDSIG .* $key\$" <<< "$status" && ! grep -qE "^\[GNUPG:\] (BADSIG|REVKEYSIG|ERRSIG)" <<< "$status"; then
    echo "$want" > "$seen"
    return 0
  fi
  echo "$name: the upstream signature doesn't check out (seed/signatures.txt, key $key)" >&2
  return 1
}

cd "$DL"
if [ "$pin" = "--pin" ]; then
  grep -v '^#' "$HERE/sources.txt" | awk 'NF {print $3}' | xargs sha256sum > "$HERE/sources.sha256"
  echo "pinned $(wc -l < "$HERE/sources.sha256") files"
else
  sha256sum -c --quiet "$HERE/sources.sha256" || { echo "hash mismatch" >&2; exit 1; }
  echo "all $(wc -l < "$HERE/sources.sha256") seed sources verified"
fi
if [ "$pin" != "--pin" ] && [ -f "$HERE/signatures.txt" ]; then
  command -v gpg >/dev/null || { echo "gpg is needed to check upstream signatures (Debian/Ubuntu: gnupg)" >&2; exit 1; }
  # shellcheck source=../host/versions.env
  . "$HERE/../host/versions.env"
  signed=0
  while read -r name how key; do
    [ -z "${name:-}" ] || [ "${name:0:1}" = "#" ] && continue
    if [ "$name" = linux ]; then
      # The kernel isn't in sources.txt: it's pinned in versions.env.
      file=linux-$KERNEL_VERSION.tar.xz
    else
      file=""
      read -r _ _ file _ < <(awk -v n="$name" '$1 == n' "$HERE/sources.txt") || true
      [ -n "$file" ] || { echo "signatures.txt names $name, which isn't in sources.txt" >&2; exit 1; }
    fi
    [ -s "$DL/$file" ] || continue
    if signature "$name" "$file" "$how" "$key"; then signed=$((signed + 1)); else fails=1; fi
  done < "$HERE/signatures.txt"
  echo "$signed upstream signatures verified"
fi
exit $fails
