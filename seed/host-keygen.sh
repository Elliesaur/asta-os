#!/usr/bin/env bash
# Print the path of an ssh-keygen that supports post-quantum mldsa44-ed25519
# signatures (OpenSSH 10.6 or newer). If the host's is too old, build the
# pinned upstream OpenSSH's ssh-keygen once, without OpenSSL, into build/host-tools.
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
REPO=$(cd "$HERE/.." && pwd)
TOOLS=$REPO/build/host-tools
DL=$REPO/build/dl

# Supported if it can make a throwaway mldsa44-ed25519 key.
supports_pqc() {
  local d; d=$(mktemp -d)
  "$1" -q -t mldsa44-ed25519 -N '' -C probe -f "$d/k" >/dev/null 2>&1
  local rc=$?
  rm -rf "$d"
  return $rc
}

if command -v ssh-keygen >/dev/null && supports_pqc "$(command -v ssh-keygen)"; then
  command -v ssh-keygen
  exit 0
fi
if [ -x "$TOOLS/ssh-keygen" ] && supports_pqc "$TOOLS/ssh-keygen"; then
  echo "$TOOLS/ssh-keygen"
  exit 0
fi

read -r _ version file url _ < <(awk '$1 == "openssh"' "$HERE/sources.txt")
mkdir -p "$DL" "$TOOLS"
if [ ! -s "$DL/$file" ]; then
  curl -fsSL --retry 2 -o "$DL/$file.part" "$url" && mv "$DL/$file.part" "$DL/$file"
fi
(cd "$DL" && grep " $file\$" "$HERE/sources.sha256" | sha256sum -c --quiet -) || { echo "OpenSSH tarball hash mismatch" >&2; exit 1; }
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
tar -C "$work" -xf "$DL/$file"
echo "building ssh-keygen from OpenSSH $version (post-quantum signatures, no OpenSSL)..." >&2
(cd "$work"/openssh-* && ./configure --without-openssl --without-zlib --without-pam >"$work/build.log" 2>&1 &&
  make -j"$(nproc)" ssh-keygen >>"$work/build.log" 2>&1 && install -m 755 ssh-keygen "$TOOLS/ssh-keygen") ||
  { tail -20 "$work/build.log" >&2; exit 1; }
supports_pqc "$TOOLS/ssh-keygen" || { echo "built ssh-keygen lacks mldsa44-ed25519" >&2; exit 1; }
echo "$TOOLS/ssh-keygen"
