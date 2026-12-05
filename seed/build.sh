#!/usr/bin/env bash
# Build Asta's seed from pinned source.
#
# The seed is the sealed workbench: a merged-/usr tree (compilers, GNU basics,
# debug and disk tools, git, curl, Rust, Claude Code) that Asta mounts on /usr.
#
#   seed/build.sh             build everything not built yet (resumable)
#   seed/build.sh PKG...      (re)build just these packages
#
# Stages, all on the host, no root needed:
#   1. cross toolchain: binutils, gcc (C), kernel headers, musl, gcc (C, C++)
#      targeting x86_64-linux-musl, with the seed tree itself as its sysroot;
#   2. every seed package cross-compiled into the seed tree;
#   3. perl, built natively inside the seed tree (perl doesn't cross-compile
#      cleanly), using the seed's own compiler: a first real test of the seed.
#
# Output: build/seed/root (usr/ is the seed). Logs: build/seed/logs/<pkg>.log
set -euo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
REPO=$(cd "$HERE/.." && pwd)
DL=$REPO/build/dl
SEED=$REPO/build/seed
ROOT=$SEED/root          # sysroot for the cross compiler, and the seed itself
CROSS=$SEED/cross        # the cross toolchain (host programs)
WORK=$SEED/work
LOGS=$SEED/logs
STAMPS=$SEED/stamps
T=x86_64-linux-musl
BT=$(gcc -dumpmachine)
J=$(nproc)
export PATH=$CROSS/bin:$PATH
export FORCE_UNSAFE_CONFIGURE=1   # tar and coreutils refuse to configure as root otherwise
export LC_ALL=C

source "$REPO/host/versions.env"   # kernel version, for the headers
mkdir -p "$ROOT/usr/bin" "$ROOT/usr/lib" "$ROOT/usr/include" "$CROSS" "$WORK" "$LOGS" "$STAMPS"
for d in bin sbin lib; do [ -e "$ROOT/$d" ] || ln -s "usr/${d/sbin/bin}" "$ROOT/$d"; done
[ -e "$ROOT/usr/sbin" ] || ln -s bin "$ROOT/usr/sbin"
[ -e "$ROOT/usr/lib64" ] || ln -s lib "$ROOT/usr/lib64"

version() { awk -v n="$1" '$1 == n {print $2}' "$HERE/sources.txt"; }
src_file() { awk -v n="$1" '$1 == n {print $3}' "$HERE/sources.txt"; }

# Unpack a source into $WORK and cd into it.
unpack() {
  local name=$1 f
  f=$(src_file "$name")
  rm -rf "${WORK:?}/$name"
  mkdir -p "$WORK/$name"
  tar -C "$WORK/$name" --no-same-owner -xf "$DL/$f"
  cd "$WORK/$name"/*/
}

# Cross-compile a typical autotools package into the seed.
cross_env() {
  export CC=$T-gcc CXX=$T-g++ AR=$T-ar RANLIB=$T-ranlib STRIP=$T-strip LD=$T-ld NM=$T-nm
  export PKG_CONFIG_SYSROOT_DIR=$ROOT PKG_CONFIG_LIBDIR=$ROOT/usr/lib/pkgconfig:$ROOT/usr/share/pkgconfig
  # gnu17, not GCC 16's default C23: many released packages (GMP 6.3.0's
  # configure, for one) aren't valid C23 yet.
  export CFLAGS="-O2 -pipe -std=gnu17" CXXFLAGS="-O2 -pipe"
  # Answers to configure checks that would need to run a program, which a
  # cross build can't do. Each is a known fact about musl on x86_64.
  export gl_cv_func_strcasecmp_works=yes
  # No info manuals in the seed, so never regenerate them (needs texinfo).
  export MAKEINFO=true
}
autotools() {
  cross_env
  ./configure --host=$T --build=$BT --prefix=/usr --sysconfdir=/etc --localstatedir=/var \
    --disable-nls "$@"
  make -j"$J"
  make DESTDIR="$ROOT" install
}

# ------------------------------------------------------------------ stage 1

b_binutils_cross() {
  unpack binutils
  mkdir b
  cd b
  ../configure --target=$T --prefix="$CROSS" --with-sysroot="$ROOT" --disable-nls \
    --disable-werror --disable-multilib --disable-gprofng --disable-gdb --disable-sim
  make -j"$J"
  make install
}

gcc_src() {  # unpack gcc with gmp, mpfr and mpc inside, as gcc likes
  unpack gcc
  local src=$PWD
  for p in gmp mpfr mpc; do
    mkdir -p "$WORK/gcc-$p"
    tar -C "$WORK/gcc-$p" --no-same-owner -xf "$DL/$(src_file $p)"
    mv "$WORK/gcc-$p"/*/ "$src/$p"
    rmdir "$WORK/gcc-$p"
  done
}

b_gcc_cross1() {
  gcc_src
  mkdir b
  cd b
  ../configure --target=$T --prefix="$CROSS" --with-sysroot="$ROOT" --enable-languages=c \
    --disable-shared --disable-threads --disable-multilib --disable-nls --disable-bootstrap \
    --disable-libatomic --disable-libgomp --disable-libquadmath --disable-libssp --disable-libvtv \
    --disable-libstdcxx --disable-libsanitizer --with-newlib --without-headers
  make -j"$J" all-gcc all-target-libgcc
  make install-gcc install-target-libgcc
}

b_linux_headers() {
  # Verify the kernel tarball (pinned in host/versions.env) and always unpack a
  # fresh copy for the headers, never trusting an earlier extraction.
  local tarball=$DL/linux-$KERNEL_VERSION.tar.xz
  [ -s "$tarball" ] || curl -fsSL --retry 2 -o "$tarball" "$KERNEL_URL"
  echo "$KERNEL_SHA256  $tarball" | sha256sum -c --quiet - || { echo "kernel tarball hash mismatch" >&2; return 1; }
  rm -rf "$WORK/linux-src"
  mkdir -p "$WORK/linux-src"
  tar -C "$WORK/linux-src" --no-same-owner -xf "$tarball"
  local src=$WORK/linux-src/linux-$KERNEL_VERSION
  # `make headers` + a copy: headers_install would need rsync.
  make -C "$src" O="$WORK/linux-headers" ARCH=x86_64 headers
  find "$WORK/linux-headers/usr/include" \( -name '.*' -o -name '*.cmd' \) -delete
  cp -r "$WORK/linux-headers/usr/include/." "$ROOT/usr/include/"
}

b_musl() {
  unpack musl
  CC=$T-gcc CROSS_COMPILE=$T- ./configure --target=$T --prefix=/usr --syslibdir=/lib
  make -j"$J"
  make DESTDIR="$ROOT" install
  # musl links its loader with an absolute path; make it relative so the seed
  # holds no absolute symlinks (seed/get.sh rejects them).
  ln -sf libc.so "$ROOT/usr/lib/ld-musl-x86_64.so.1"
}

b_gcc_cross2() {
  gcc_src
  mkdir b
  cd b
  ../configure --target=$T --prefix="$CROSS" --with-sysroot="$ROOT" --enable-languages=c,c++ \
    --enable-shared --enable-threads=posix --disable-multilib --disable-nls --disable-bootstrap \
    --disable-libsanitizer --disable-libvtv --enable-libstdcxx-time --enable-default-pie
  make -j"$J"
  make install
}

# ------------------------------------------------------------------ stage 2: toolchain in the seed

b_binutils() {
  unpack binutils
  mkdir b
  cd b; cross_env
  ../configure --build=$BT --host=$T --target=$T --prefix=/usr --disable-nls --disable-werror \
    --disable-multilib --disable-gprofng --disable-gdb --disable-sim --enable-plugins
  make -j"$J"
  make DESTDIR="$ROOT" install
}

b_gcc() {
  gcc_src
  mkdir b
  cd b; cross_env
  # GCC is its own exception to gnu17: its target libraries (libgcc) are
  # written for C23, where bool is a keyword, and inherit these CFLAGS.
  export CFLAGS="-O2 -pipe"
  ../configure --build=$BT --host=$T --target=$T --prefix=/usr --with-build-sysroot="$ROOT" \
    --enable-languages=c,c++ --enable-shared --enable-threads=posix --disable-multilib \
    --disable-nls --disable-bootstrap --disable-libsanitizer --disable-libvtv \
    --enable-libstdcxx-time --enable-default-pie
  make -j"$J"
  make DESTDIR="$ROOT" install
  ln -sf gcc "$ROOT/usr/bin/cc"
  # musl threads default to a 128 KB stack; give programs built by the seed 2 MB
  # (the usual trap: deep recursion crashing under musl).
  # The native compiler's own specs (never the cross compiler's: those say
  # cross_compile 1, and the compiler then never searches /usr/lib). It's a musl
  # program, so run it through musl's loader.
  local specs
  specs=$(LD_LIBRARY_PATH="$ROOT/usr/lib" "$ROOT/usr/lib/libc.so" "$ROOT/usr/bin/gcc" -dumpspecs)
  printf '%s\n' "$specs" | grep -A1 '^\*cross_compile:' | grep -qx 0 || { echo "seed gcc thinks it's a cross compiler" >&2; return 1; }
  local dir=$ROOT/usr/lib/gcc/$T/$(version gcc)
  printf '%s\n' "$specs" | awk '/^\*link:/ {print; getline; print $0 " %{!shared:%{!r:-z stack-size=2097152}}"; next} {print}' > "$dir/specs"
}

# ------------------------------------------------------------------ stage 2: libraries

b_zlib() {
  unpack zlib; cross_env
  CHOST=$T ./configure --prefix=/usr
  make -j"$J"
  make DESTDIR="$ROOT" install
}

b_ncurses() {
  unpack ncurses
  autotools --with-shared --without-debug --without-ada --enable-widec --without-normal \
    --with-build-cc=gcc --enable-pc-files --with-pkg-config-libdir=/usr/lib/pkgconfig \
    --disable-stripping --without-manpages --with-termlib=tinfo
  # Let programs that ask for the narrow names get the wide ones. `rm -f` first:
  # writing through an existing symlink would overwrite the real library.
  for lib in ncurses form panel menu; do
    rm -f "$ROOT/usr/lib/lib$lib.so"
    echo "INPUT(-l${lib}w)" > "$ROOT/usr/lib/lib$lib.so"
    if [ -e "$ROOT/usr/lib/pkgconfig/${lib}w.pc" ]; then ln -sf "${lib}w.pc" "$ROOT/usr/lib/pkgconfig/$lib.pc"; fi
  done
  # The terminfo library is named plainly (--with-termlib=tinfo); some
  # configure scripts look for the wide name.
  rm -f "$ROOT/usr/lib/libtinfow.so"
  echo "INPUT(-ltinfo)" > "$ROOT/usr/lib/libtinfow.so"
  # Never leave a linker script where a shared library belongs.
  for so in "$ROOT"/usr/lib/libtinfo.so.* "$ROOT"/usr/lib/libncursesw.so.*; do
    [ -L "$so" ] && continue
    case "$(command file -b "$so")" in ELF*) ;; *) echo "broken library: $so" >&2; return 1 ;; esac
  done
  ln -sf ncursesw "$ROOT/usr/include/ncurses" 2>/dev/null || true
  for h in "$ROOT"/usr/include/ncursesw/*.h; do ln -sf "ncursesw/$(basename "$h")" "$ROOT/usr/include/$(basename "$h")"; done
}

b_mbedtls() {
  unpack mbedtls; cross_env
  make -j"$J" lib CC=$T-gcc AR=$T-ar SHARED=1
  make install DESTDIR="$ROOT/usr" SHARED=1
}

b_expat() { unpack expat; autotools --without-docbook --without-examples --without-tests; }
# gdb needs GMP and MPFR as real libraries (gcc only uses them in-tree).
b_gmp() { unpack gmp; autotools --enable-cxx=no; }
b_mpfr() { unpack mpfr; autotools --with-gmp="$ROOT/usr"; }

# ------------------------------------------------------------------ stage 2: basics

b_bash() {
  unpack bash
  # Upstream's official patches, in order (sources.txt names them bash53-NNN).
  local p
  for p in $(awk '$1 ~ /^bash53-[0-9]+$/ {print $3}' "$HERE/sources.txt" | sort); do
    patch -p0 -s -i "$DL/$p"
  done
  autotools --without-bash-malloc --enable-readline --with-installed-readline=no
  ln -sf bash "$ROOT/usr/bin/sh"
}
b_coreutils() { unpack coreutils; autotools --enable-no-install-program=kill,uptime --without-openssl; }
b_grep() { unpack grep; autotools; }
b_sed() { unpack sed; autotools; }
b_gawk() { unpack gawk; autotools --without-readline; }
b_findutils() { unpack findutils; autotools; }
b_diffutils() { unpack diffutils; autotools; }
b_patch() { unpack patch; autotools; }
b_tar() { unpack tar; autotools; }
b_gzip() { unpack gzip; autotools; }
b_xz() { unpack xz; autotools --disable-doc; }
b_make() { unpack make; autotools --without-guile; }
b_less() { unpack less; autotools; }
b_m4() { unpack m4; autotools; }
b_bison() { unpack bison; autotools; }
b_flex() { unpack flex; ac_cv_func_malloc_0_nonnull=yes ac_cv_func_realloc_0_nonnull=yes autotools; ln -sf flex "$ROOT/usr/bin/lex"; }
b_bc() {  # its doc/ Makefile calls makeinfo directly, so leave the manuals out
  unpack bc; cross_env
  sed -i 's/^SUBDIRS = lib bc dc doc$/SUBDIRS = lib bc dc/' Makefile.in
  ./configure --host=$T --build=$BT --prefix=/usr --disable-nls
  make -j"$J"
  make DESTDIR="$ROOT" install
}
b_cpio() { unpack cpio; autotools; }

b_zstd() {
  unpack zstd; cross_env
  make -j"$J" -C lib CC=$T-gcc AR=$T-ar PREFIX=/usr
  make -j"$J" -C programs CC=$T-gcc PREFIX=/usr HAVE_ZLIB=0 HAVE_LZMA=0 HAVE_LZ4=0
  make -C lib install PREFIX=/usr DESTDIR="$ROOT"
  make -C programs install PREFIX=/usr DESTDIR="$ROOT"
}

# ------------------------------------------------------------------ stage 2: network, source control

b_curl() {
  unpack curl
  autotools --with-mbedtls="$ROOT/usr" --with-ca-bundle=/usr/share/asta/cacert.pem \
    --without-zlib --without-zstd --without-brotli --without-libpsl --without-libidn2 \
    --without-nghttp2 --without-ngtcp2 --without-nghttp3 --without-libssh2 --without-librtmp \
    --disable-ldap --disable-ldaps --disable-docs --disable-manual
}

b_cacert() {
  mkdir -p "$ROOT/usr/share/asta"
  cp "$DL/$(src_file cacert)" "$ROOT/usr/share/asta/cacert.pem"
}

b_git() {
  unpack git; cross_env
  local opts=(prefix=/usr CC=$T-gcc AR=$T-ar uname_S=Linux uname_M=x86_64 NO_PERL=1 NO_PYTHON=1
    NO_TCLTK=1 NO_GETTEXT=1 NO_CURL=1 NO_EXPAT=1 NO_OPENSSL=1 NO_INSTALL_HARDLINKS=1
    NO_REGEX=NeedsStartEnd ZLIB_PATH="$ROOT/usr" SHELL_PATH=/bin/sh)
  make -j"$J" "${opts[@]}" all
  make "${opts[@]}" DESTDIR="$ROOT" install
}

# ------------------------------------------------------------------ stage 2: debug and disks

b_gdb() {
  unpack gdb
  mkdir b
  cd b; cross_env
  ../configure --build=$BT --host=$T --target=$T --prefix=/usr --disable-nls --disable-werror \
    --with-expat --with-libexpat-prefix="$ROOT/usr" --without-python --without-guile \
    --without-babeltrace --without-debuginfod --without-zstd --with-system-zlib \
    --disable-sim --disable-gprofng --disable-binutils --disable-ld --disable-gas --disable-gold
  make -j"$J" all-gdb
  make DESTDIR="$ROOT" install-gdb
}

b_strace() { unpack strace; autotools --enable-mpers=no --disable-gcc-Werror; }

b_util_linux() {
  unpack util-linux
  autotools --disable-all-programs --enable-libblkid --enable-libuuid --enable-libmount \
    --enable-libsmartcols --enable-libfdisk --enable-fdisks --enable-mount --enable-losetup \
    --enable-blkid --enable-lsblk --enable-findmnt --without-python --without-systemd \
    --without-udev --without-tinfo --disable-makeinstall-chown --disable-makeinstall-setuid \
    --disable-bash-completion --disable-asciidoc --disable-poman
}

b_e2fsprogs() {
  unpack e2fsprogs
  autotools --disable-libblkid --disable-libuuid --disable-uuidd --disable-fsck \
    --disable-e2initrd-helper --disable-debugfs --disable-imager --without-libarchive
}

b_dosfstools() { unpack dosfstools; autotools --enable-compat-symlinks; }

# OpenSSH without OpenSSL: its own Ed25519, ML-DSA and ML-KEM implementations.
# Gives post-quantum ssh/sshd (mlkem768x25519 key exchange) and ssh-keygen -Y
# signatures with mldsa44-ed25519, which sign the seed manifest.
b_openssh() {
  unpack openssh
  # Upstream portability bug: auth-passwd.c calls free() without <stdlib.h>,
  # which glibc pulls in indirectly and musl doesn't. One include, no logic change.
  grep -q '^#include <stdlib.h>' auth-passwd.c || sed -i '0,/^#include "includes.h"/s//#include "includes.h"\n#include <stdlib.h>/' auth-passwd.c
  autotools --without-openssl --without-zlib --without-pam --without-selinux \
    --without-kerberos5 --without-libedit --sysconfdir=/etc/ssh \
    --with-privsep-path=/var/empty --with-pid-dir=/run --disable-strip
  chmod u-s,g-s "$ROOT/usr/libexec/ssh-keysign"
}

b_rust() {
  unpack rust
  ./install.sh --prefix=/usr --destdir="$ROOT" --disable-ldconfig \
    --components=rustc,cargo,rust-std-x86_64-unknown-linux-musl
}

# Time zones: IANA's tz database, compiled with IANA's own zic (built for the host).
b_tzdata() {
  local w=$WORK/tzdata
  rm -rf "$w"
  mkdir -p "$w"
  tar -C "$w" -xf "$DL/$(src_file tzcode)"
  tar -C "$w" -xf "$DL/$(src_file tzdata)"
  make -C "$w" CC=gcc zic
  mkdir -p "$ROOT/usr/share/zoneinfo"
  (cd "$w" && ./zic -d "$ROOT/usr/share/zoneinfo" africa antarctica asia australasia europe \
    northamerica southamerica etcetera backward factory)
  cp "$w/zone1970.tab" "$w/iso3166.tab" "$ROOT/usr/share/zoneinfo/"
}

b_claude() {
  install -m 755 "$DL/$(src_file claude)" "$ROOT/usr/bin/claude"
}

# ------------------------------------------------------------------ stage 3: native, inside the seed

# Run a command inside the seed tree with the seed's own tools, as a fake root.
in_seed() {
  mkdir -p "$ROOT/dev" "$ROOT/proc" "$ROOT/tmp" "$ROOT/build"
  unshare --map-root-user --mount --pid --fork sh -c '
    mount --rbind /dev "$1/dev" && mount -t proc proc "$1/proc" && mount --bind "$2" "$1/build" &&
    exec chroot "$1" /usr/bin/env -i PATH=/usr/bin HOME=/build LC_ALL=C /usr/bin/bash -c "$3"
  ' sh "$ROOT" "$WORK" "$1"
}

b_perl() {
  unpack perl
  in_seed "cd /build/perl/perl-$(version perl) && sh Configure -des -Dprefix=/usr -Dvendorprefix=/usr \
    -Dman1dir=none -Dman3dir=none -Duseshrplib=false -Dusethreads && make -j$J && make install"
}

# ------------------------------------------------------------------ driver

# ------------------------------------------------------------------ Wi-Fi and fonts (M2)

# OpenSSL for wpa_supplicant (WPA2/WPA3; never hand-written crypto). Shared
# libraries and the openssl tool; no docs, no tests. Its config directory is
# /etc/ssl, where Asta's CA bundle is.
b_openssl() {
  unpack openssl; cross_env
  ./Configure linux-x86_64 --prefix=/usr --openssldir=/etc/ssl --libdir=lib shared no-tests no-docs
  make -j"$J"
  make DESTDIR="$ROOT" install_sw
}

b_libnl() { unpack libnl; autotools --disable-cli --disable-debug --disable-static; }

b_wpa_supplicant() {
  unpack wpa_supplicant; cross_env
  cd wpa_supplicant
  cat > .config <<'CONF'
CONFIG_DRIVER_NL80211=y
CONFIG_LIBNL32=y
CONFIG_TLS=openssl
CONFIG_CTRL_IFACE=y
CONFIG_BACKEND=file
CONFIG_ELOOP=eloop
CONFIG_L2_PACKET=linux
CONFIG_IEEE80211W=y
CONFIG_SAE=y
CONFIG_OWE=y
CONFIG_AP=y
CONFIG_IEEE8021X_EAPOL=y
CONFIG_EAP_PEAP=y
CONFIG_EAP_MSCHAPV2=y
CONFIG_EAP_TLS=y
CONFIG_EAP_TTLS=y
CONF
  make -j"$J" CC="$CC" PKG_CONFIG=pkg-config BINDIR=/usr/bin LIBDIR=/usr/lib
  make install DESTDIR="$ROOT" BINDIR=/usr/bin LIBDIR=/usr/lib
}

# libelf only: the kernel's objtool needs it, so Asta can build its own kernel.
# elfutils' configure insists on argp, fts and obstack, which musl lacks; only
# its tools and libdw use them, never libelf. Empty stubs answer configure's
# link checks, and only lib/ and libelf/ are built and installed.
b_elfutils() {
  unpack elfutils; cross_env
  mkdir stub
  for f in argp_parse:argp fts_close:fts _obstack_free:obstack; do
    echo "int ${f%%:*}(void) { return 0; }" > "stub/${f#*:}.c"
    $CC -c "stub/${f#*:}.c" -o "stub/${f#*:}.o"
    $AR rcs "stub/lib${f#*:}.a" "stub/${f#*:}.o"
  done
  # lib/ (linked into libelf) has two files for the tools that include argp.h:
  # just the names they mention, so they compile; libelf never calls them.
  cat > stub/argp.h <<'ARGP'
#ifndef ASTA_ARGP_STUB_H
#define ASTA_ARGP_STUB_H
#include <errno.h>
#include <stdio.h>
typedef int error_t;
struct argp_option { const char *name; int key; const char *arg; int flags; const char *doc; int group; };
struct argp_state;
struct argp_child;
struct argp { const struct argp_option *options; error_t (*parser)(int, char *, struct argp_state *);
  const char *args_doc; const char *doc; const struct argp_child *children;
  char *(*help_filter)(int, const char *, void *); const char *argp_domain; };
struct argp_state { const struct argp *root_argp; int argc; char **argv; int next; unsigned flags;
  unsigned arg_num; int quoted; void *input; void **child_inputs; void *hook; char *name;
  FILE *err_stream; FILE *out_stream; void *pstate; };
#define ARGP_ERR_UNKNOWN E2BIG
#define ARGP_HELP_SEE 0x04
#define OPTION_ARG_OPTIONAL 0x1
void argp_help(const struct argp *, FILE *, unsigned, char *);
extern void (*argp_program_version_hook)(FILE *, struct argp_state *);
extern const char *argp_program_bug_address;
#endif
ARGP
  ./configure --host=$T --build=$BT --prefix=/usr --disable-nls --disable-debuginfod --disable-libdebuginfod \
    --without-bzlib --without-lzma --without-zstd --disable-demangler LDFLAGS="-L$PWD/stub" CPPFLAGS="-I$PWD/stub"
  make -C lib -j"$J"
  make -C libelf -j"$J"
  make -C libelf DESTDIR="$ROOT" install
  install -m 644 config/libelf.pc "$ROOT/usr/lib/pkgconfig/libelf.pc"
}

# DejaVu (free license): the text of Asta's GUI and terminal.
b_dejavu() {
  unpack dejavu
  mkdir -p "$ROOT/usr/share/fonts/dejavu"
  install -m 644 ttf/*.ttf "$ROOT/usr/share/fonts/dejavu/"
  install -m 644 LICENSE "$ROOT/usr/share/fonts/dejavu/LICENSE"
}

ORDER=(binutils_cross gcc_cross1 linux_headers musl gcc_cross2
       binutils gcc zlib ncurses mbedtls expat gmp mpfr
       bash coreutils grep sed gawk findutils diffutils patch tar gzip xz zstd make less
       m4 bison flex bc cpio
       curl cacert git gdb strace util_linux e2fsprogs dosfstools openssh
       openssl libnl wpa_supplicant elfutils dejavu
       tzdata rust claude
       perl)

run() {
  local p=$1
  echo "== $p"
  local start=$SECONDS
  # Not `if ( ... )`: bash ignores set -e inside a condition, so only a
  # recipe's last command would count and earlier failures would pass silently.
  local rc=0
  set +e
  ( set -euo pipefail; "b_$p" ) >"$LOGS/$p.log" 2>&1
  rc=$?
  set -e
  if [ "$rc" = 0 ]; then
    touch "$STAMPS/$p"
    find "$ROOT/usr/lib" -name '*.la' -delete 2>/dev/null || true
    echo "   ok ($((SECONDS - start)) s)"
  else
    echo "   FAILED after $((SECONDS - start)) s; last lines of $LOGS/$p.log:" >&2
    tail -25 "$LOGS/$p.log" >&2
    exit 1
  fi
}

# Stamps belong to the recipes that made them. If the fingerprint changed (any
# recipe, pin or the kernel version), everything is rebuilt from a clean tree:
# "same fingerprint, same seed" only holds if nothing older is mixed in.
FP=$("$HERE/cache.sh" fingerprint)
if [ "${1:-}" = "--clean" ]; then
  shift
  echo "== clean build: removing build/seed (downloads in build/dl are kept)"
  rm -rf "${SEED:?}/root" "${SEED:?}/cross" "${SEED:?}/work" "${SEED:?}/stamps" "${SEED:?}/logs"
  mkdir -p "$ROOT/usr/bin" "$ROOT/usr/lib" "$ROOT/usr/include" "$CROSS" "$WORK" "$LOGS" "$STAMPS"
  for d in bin sbin lib; do ln -s "usr/${d/sbin/bin}" "$ROOT/$d"; done
  ln -s bin "$ROOT/usr/sbin"
  ln -s lib "$ROOT/usr/lib64"
fi
# A tree with stamps from other recipes, or files but no fingerprint at all
# (built before fingerprints existed), needs --clean too.
if { [ -n "$(ls -A "$STAMPS")" ] || [ -n "$(ls -A "$ROOT/usr/lib" 2>/dev/null)" ]; } &&
   [ "$(cat "$STAMPS/.fingerprint" 2>/dev/null)" != "$FP" ]; then
  echo "build/seed was built from different recipes (fingerprint changed); run: seed/build.sh --clean" >&2
  exit 1
fi
echo "$FP" > "$STAMPS/.fingerprint"

"$HERE/fetch.sh"
if [ $# -gt 0 ]; then
  for p in "$@"; do run "${p//-/_}"; done
else
  for p in "${ORDER[@]}"; do [ -e "$STAMPS/$p" ] || run "$p"; done
  echo "== seed done: $(du -sh "$ROOT/usr" | cut -f1) in build/seed/root/usr"
fi
