#!/usr/bin/env bash
# Regression tests for seed/get.sh. Each case is a correctly SIGNED but hostile
# seed (from the M1 safety review): get.sh must refuse it without running or
# writing anything outside its own folders. Uses a throwaway key in a temporary
# copy of the repository; the real seed/allowed_signers is never touched.
#
# Run: seed/tests/test_get.sh
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
REAL=$(cd "$HERE/../.." && pwd)
KEYGEN=$("$REAL/seed/host-keygen.sh")
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT
pass=0 fail=0

# A throwaway copy of the repository with its own trust anchor.
mkdir -p "$T/repo/seed" "$T/repo/host" "$T/repo/build/dl" "$T/repo/build/host-tools"
cp "$REAL"/seed/*.sh "$REAL/seed/sources.txt" "$REAL/seed/sources.sha256" "$T/repo/seed/"
cp "$REAL/host/versions.env" "$T/repo/host/"
cp "$KEYGEN" "$T/repo/build/host-tools/ssh-keygen"
# A small stand-in for Claude Code, pinned like the real one, so the test runs
# on a fresh clone without the 387 MB download.
claude_file=$(awk '$1 == "claude" {print $3}' "$REAL/seed/sources.txt")
printf '#!/bin/sh\necho stand-in\n' > "$T/repo/build/dl/$claude_file"
grep -v " $claude_file\$" "$REAL/seed/sources.sha256" > "$T/repo/seed/sources.sha256"
(cd "$T/repo/build/dl" && sha256sum "$claude_file") >> "$T/repo/seed/sources.sha256"
"$KEYGEN" -q -t mldsa44-ed25519 -N '' -C test -f "$T/key"
echo "asta-seed-publisher namespaces=\"asta-seed\" $(cat "$T/key.pub")" > "$T/repo/seed/allowed_signers"
FP=$("$T/repo/seed/cache.sh" fingerprint)
MARK=$T/pwned

# make_seed NAME [hook]: build a tiny signed seed; `hook` edits the tree or manifest.
make_seed() {
  local name=$1 hook=${2:-}
  local tree=$T/tree-$name out=$T/mirror-$name/$FP
  rm -rf "$tree" "$T/mirror-$name"
  mkdir -p "$tree/usr/bin" "$tree/usr/lib" "$tree/usr/share" "$out"
  echo "#!/bin/sh" > "$tree/usr/bin/hello"
  ln -s usr/bin "$tree/bin"
  [ -z "$hook" ] || "$hook" tree "$tree"
  tar -C "$tree" --numeric-owner -cf - . | zstd -q > "$out/asta-seed.tar.zst.part00"
  local sum size
  sum=$(sha256sum "$out/asta-seed.tar.zst.part00" | cut -d' ' -f1)
  size=$(stat -c %s "$out/asta-seed.tar.zst.part00")
  printf 'asta-seed-manifest 1\nfingerprint %s\nbuilt now\npackages hello\npart asta-seed.tar.zst.part00 %s %s\n' \
    "$FP" "$sum" "$size" > "$out/manifest.txt"
  [ -z "$hook" ] || "$hook" manifest "$out"
  "$KEYGEN" -Y sign -n asta-seed -f "$T/key" "$out/manifest.txt" 2>/dev/null
}

expect() {  # expect accept|refuse NAME DESCRIPTION [TEXT the output must contain]
  local want=$1 name=$2 what=$3 reason=${4:-} got
  rm -rf "$T/repo/build/seed"
  if "$T/repo/seed/get.sh" --from "$T/mirror-$name" >"$T/out-$name" 2>&1; then got=accept; else got=refuse; fi
  if [ "$got" = "$want" ] && [ ! -e "$MARK" ] && { [ -z "$reason" ] || grep -qF "$reason" "$T/out-$name"; }; then
    echo "ok   $what"; pass=$((pass + 1))
  else
    echo "FAIL $what (wanted $want, got $got$( [ -e "$MARK" ] && echo ', and a command ran'))"
    sed 's/^/     /' "$T/out-$name" | tail -5
    fail=$((fail + 1))
  fi
}

# --- hooks: each makes one hostile variant
size_injection() {  # size field becomes x[$(touch MARK)], which bash arithmetic would run
  [ "$1" = manifest ] || return 0
  MARK="$MARK" python3 -c 'import os,re,sys; p=sys.argv[1]; t=open(p).read()
t=re.sub(r"^(part \S+ \S+) \d+$", lambda m: m.group(1)+" x[$(touch "+os.environ["MARK"]+")]", t, flags=re.M)
open(p,"w").write(t)' "$2/manifest.txt"
}
abs_symlink()    { [ "$1" = tree ] && ln -s /etc "$2/usr/share/escape"; true; }
rel_escape()     { [ "$1" = tree ] && ln -s ../../../../.. "$2/usr/share/up"; true; }
usr_is_link()    { [ "$1" = tree ] && { mv "$2/usr" "$2/real-usr"; ln -s real-usr "$2/usr"; }; true; }
setuid_file()    { [ "$1" = tree ] && chmod 4755 "$2/usr/bin/hello"; true; }
fifo_file()      { [ "$1" = tree ] && mkfifo "$2/usr/share/pipe"; true; }
bad_part_name()  { [ "$1" = manifest ] && sed -i 's/^part asta-seed\.tar\.zst\.part00 /part ..\/..\/evil /' "$2/manifest.txt"; true; }
bad_package()    { [ "$1" = manifest ] && sed -i 's/^packages .*/packages ..\/..\/x */' "$2/manifest.txt"; true; }
extra_line()     { [ "$1" = manifest ] && echo "run rm -rf /" >> "$2/manifest.txt"; true; }
shrunk_size()    { [ "$1" = manifest ] && sed -i 's/^part \(.*\) \([0-9]*\)$/part \1 10/' "$2/manifest.txt"; true; }

make_seed good;                     expect accept good  "a good signed seed installs"
[ -f "$T/repo/build/seed/stamps/.fingerprint" ] && echo "ok   install records the fingerprint" && pass=$((pass + 1)) ||
  { echo "FAIL install didn't record the fingerprint"; fail=$((fail + 1)); }
make_seed size size_injection;      expect refuse size  "command in the size field is never run"
make_seed abs abs_symlink;          expect refuse abs   "absolute symlink is refused" "absolute symlink"
make_seed rel rel_escape;           expect refuse rel   "symlink escaping the tree is refused" "pointing outside"
make_seed usr usr_is_link;          expect refuse usr   "usr as a symlink is refused" "real usr directory"
make_seed suid setuid_file;         expect refuse suid  "setuid file is refused" "setuid"
make_seed fifo fifo_file;           expect refuse fifo  "FIFO is refused" "FIFO"
make_seed name bad_part_name;       expect refuse name  "part name with a path is refused"
make_seed pkg bad_package;          expect refuse pkg   "package name with a path or glob is refused"
make_seed extra extra_line;         expect refuse extra "unknown manifest line is refused"
make_seed small shrunk_size;        expect refuse small "part bigger than its signed size is refused" "larger than allowed"
huge_file()      { [ "$1" = tree ] && truncate -s 9G "$2/usr/share/huge"; true; }
make_seed huge huge_file;           expect refuse huge  "seed unpacking past 8 GiB is refused" "more than 8 GiB"

make_seed unsigned
echo "fingerprint $FP" >> "$T/mirror-unsigned/$FP/manifest.txt"   # changed after signing
expect refuse unsigned "manifest changed after signing is refused" "BAD SIGNATURE"

echo "get.sh tests: $pass passed, $fail failed"
[ "$fail" = 0 ]
