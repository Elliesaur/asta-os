#!/usr/bin/env bash
# Install everything Asta needs on the build machine, then check it.
#
#   host/install-deps.sh          install packages (uses sudo) and Rust
#   host/install-deps.sh --print  only print the package list for this system
#
# Supports Debian/Ubuntu (apt), Fedora (dnf) and Arch (pacman). On anything
# else, install the equivalents of the Debian list below by hand. The
# README's "Build machine" section explains what each package is for.
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)

# Keep these three lists in step with each other and with the README.
APT=(
  build-essential flex bison bc m4 perl python3 git curl ca-certificates
  xz-utils bzip2 zstd gnupg patch libelf-dev
  util-linux fdisk dosfstools mtools e2fsprogs iproute2
  qemu-system-x86 qemu-utils ovmf squashfs-tools xorriso
)
DNF=(
  gcc gcc-c++ make glibc-static flex bison bc m4 gawk perl python3 git curl ca-certificates
  xz bzip2 zstd gnupg2 patch elfutils-libelf-devel
  util-linux dosfstools mtools e2fsprogs iproute
  qemu-system-x86-core qemu-img edk2-ovmf squashfs-tools xorriso
)
PACMAN=(
  base-devel flex bison bc m4 gawk perl python git curl ca-certificates
  xz bzip2 zstd gnupg patch libelf
  util-linux dosfstools mtools e2fsprogs iproute2
  qemu-system-x86 qemu-img edk2-ovmf squashfs-tools libisoburn
)
RUST_TARGETS=(x86_64-unknown-linux-musl x86_64-unknown-uefi)

if command -v apt-get >/dev/null; then
  pm=apt; pkgs=("${APT[@]}")
elif command -v dnf >/dev/null; then
  pm=dnf; pkgs=("${DNF[@]}")
elif command -v pacman >/dev/null; then
  pm=pacman; pkgs=("${PACMAN[@]}")
else
  echo "no apt, dnf or pacman here: install the equivalents of these Debian packages by hand:" >&2
  echo "  ${APT[*]}" >&2
  exit 1
fi

if [ "${1:-}" = "--print" ]; then
  echo "${pkgs[*]}"
  echo "plus Rust (https://rustup.rs) with: rustup target add ${RUST_TARGETS[*]}"
  exit 0
fi

sudo=""
[ "$(id -u)" = 0 ] || sudo=sudo
echo "== installing with $pm: ${pkgs[*]}"
case $pm in
  apt) $sudo apt-get update && $sudo env DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends "${pkgs[@]}" ;;
  dnf) $sudo dnf install -y "${pkgs[@]}" ;;
  pacman) $sudo pacman -S --needed --noconfirm "${pkgs[@]}" ;;
esac

# Rust: rustup (not the distribution's rustc), so the musl and UEFI targets can be added.
if ! command -v rustup >/dev/null && [ -x "$HOME/.cargo/bin/rustup" ]; then
  export PATH=$HOME/.cargo/bin:$PATH
fi
if ! command -v rustup >/dev/null; then
  echo "== installing Rust with rustup (https://rustup.rs)"
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
  export PATH=$HOME/.cargo/bin:$PATH
fi
echo "== Rust targets: ${RUST_TARGETS[*]}"
rustup target add "${RUST_TARGETS[@]}"
rustup component add clippy >/dev/null 2>&1 || true

echo
python3 "$HERE/asta.py" preflight
case ":$PATH:" in
  *":$HOME/.cargo/bin:"*) ;;
  *) echo "note: open a new shell (or run: source ~/.cargo/env) so cargo is on PATH" ;;
esac
