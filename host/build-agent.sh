#!/usr/bin/env bash
# Build the static (musl) init, agent and asta binaries into build/bin.
set -euo pipefail
# Build output must not depend on the builder's umask (a common 0002 would make
# directories group-writable, which Asta refuses for the programs it runs as root).
umask 022
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT/src"
cargo build --release --target x86_64-unknown-linux-musl
mkdir -p "$ROOT/build/bin"
cp target/x86_64-unknown-linux-musl/release/{init,agent,asta,asta-cli,asta-compositor,asta-hello,asta-term,asta-calc,asta-probe,gen,svc,asta-world,asta-pkg,asta-doom} "$ROOT/build/bin/"
echo "== build/bin: init, agent, asta, asta-cli, asta-compositor, asta-hello, asta-term, asta-calc, asta-probe, gen, svc, asta-world, asta-pkg, asta-doom"
# AstaBoot, the UEFI boot menu (its own workspace, built for UEFI).
# Its boot picture, drawn from the SVG into what AstaBoot can paint.
python3 "$ROOT/host/splash.py" "$ROOT/docs/astaos-boot.svg" "$ROOT/src/astaboot/src/splash.bin"
(cd "$ROOT/src/astaboot" && cargo build --release --target x86_64-unknown-uefi)
cp "$ROOT/src/astaboot/target/x86_64-unknown-uefi/release/astaboot.efi" "$ROOT/build/bin/astaboot.efi"
echo "== build/bin/astaboot.efi"
