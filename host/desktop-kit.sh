#!/usr/bin/env bash
# Make out/kit/: everything to try Asta in virt-manager on another computer,
# without this repository there. Copy the folder over and run its install.sh.
#
#   out/kit/asta.qcow2     the disk (as host/build.sh built it)
#   out/kit/asta.xml       the VM: UEFI without Secure Boot, NAT, SPICE with
#                          the clipboard channel (host/asta-libvirt.xml)
#   out/kit/install.sh     copies the disk into libvirt's images, defines the VM
#   out/kit/CHECKLIST.txt  what to try, and what to report
#
# Usage: host/desktop-kit.sh [--name NAME]   (the VM's name; default asta)
set -euo pipefail
umask 022
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=$ROOT/out
KIT=$OUT/kit
name=asta
if [ "${1:-}" = "--name" ]; then name=${2:?--name needs a name}; fi
case $name in *[!A-Za-z0-9_.-]*|"") echo "bad VM name: $name" >&2; exit 1 ;; esac
[ -f "$OUT/asta.qcow2" ] || { echo "no out/asta.qcow2: run host/build.sh first" >&2; exit 1; }

rm -rf "$KIT"
mkdir -p "$KIT"
cp "$OUT/asta.qcow2" "$KIT/asta.qcow2"
python3 - "$ROOT" "$name" "$KIT/asta.xml" <<'EOF'
import sys
sys.path.insert(0, sys.argv[1] + "/host")
import asta
name, path = sys.argv[2], sys.argv[3]
with open(path, "w") as f:
    f.write(asta.libvirt_xml(name, f"/var/lib/libvirt/images/{name}.qcow2"))
EOF
rev=$(git -C "$ROOT" rev-parse --short HEAD 2>/dev/null || echo unknown)

cat > "$KIT/install.sh" <<EOF
#!/usr/bin/env bash
# Put Asta ($rev) into libvirt as the VM "$name". Needs virsh (it comes with
# virt-manager), KVM, and sudo. Never overwrites an existing VM or disk.
set -euo pipefail
cd "\$(dirname "\$0")"
[ -e /dev/kvm ] || { echo "no KVM here (/dev/kvm): enable virtualization in your firmware setup" >&2; exit 1; }
command -v virsh >/dev/null || { echo "virsh isn't installed (install virt-manager)" >&2; exit 1; }
sudo=""; [ "\$(id -u)" = 0 ] || sudo=sudo
virsh="\$sudo virsh -c qemu:///system"
if \$virsh dominfo "$name" >/dev/null 2>&1; then
  echo "a VM called $name already exists: remove it first (virsh -c qemu:///system undefine --nvram $name)" >&2; exit 1
fi
disk=/var/lib/libvirt/images/$name.qcow2
if \$sudo test -e "\$disk"; then
  echo "\$disk already exists; not overwriting it. Remove it first." >&2; exit 1
fi
\$sudo cp asta.qcow2 "\$disk"
\$virsh define asta.xml
if ! \$virsh net-info default 2>/dev/null | grep -q 'Active: *yes'; then
  echo "starting libvirt's default network"
  \$virsh net-start default && \$virsh net-autostart default
fi
echo
echo "Done: open virt-manager and start \"$name\". Then follow CHECKLIST.txt."
EOF
chmod 755 "$KIT/install.sh"

cat > "$KIT/CHECKLIST.txt" <<EOF
Asta $rev: the desktop check

1. ./install.sh, then start "$name" in virt-manager and open its window.
   Expect: AstaBoot's countdown, then the first-boot questions on the screen.
   Answer them (5 = just a shell is fine; or 1 for Claude Code).

2. The GUI: in the session, run   asta gui start
   Then open a terminal in the GUI (the launcher, or from the text session:
   WAYLAND_DISPLAY=wayland-0 asta-term &).

3. Clipboard, your computer -> Asta: copy some text on your desktop, click
   the terminal window, press Ctrl+Shift+V. Expect: the text appears.

4. Clipboard, Asta -> your computer: in the terminal, run  echo hello-asta
   then drag over "hello-asta" with the mouse (it's copied when you let go),
   and paste on your desktop. Expect: hello-asta.
   Also: echo from-the-shell | asta clip copy   then paste on your desktop.

5. Mouse: move around, click windows, drag one by its title bar, scroll in
   the terminal. Expect: the pointer follows exactly, clicks land where it is.
   (Once Asta's SPICE agent is attached, the mouse goes through it.)

6. Terminals: Ctrl+Alt+F1 (text), Alt+F7 (back to the GUI), Ctrl+Alt+F2.
   Serial: View > Consoles > Serial 1, press Enter: a session there too.

7. Sound: in the session, run   asta play --tone
   Expect: a tone from your computer's speakers. If virt-manager's window
   stays silent, close it and open the VM with
   remote-viewer "\$(virsh domdisplay $name)"   which plays the same sound.

Report: which numbers worked, and for any that didn't, what you saw.
If the mouse is wrong (offset, stuck, no clicks), say how, and whether
"asta gui stop" fixes it (the mouse goes back to the tablet then).
EOF

echo "== $KIT ($(du -sh "$KIT" | cut -f1)): copy the folder to your desktop, then run its install.sh"
