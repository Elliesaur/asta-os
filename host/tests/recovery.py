#!/usr/bin/env python3
"""The recovery test: break an installed Asta from the inside, as root, one
thing at a time, restart, and see whether it comes back by itself.

Each case starts from the same freshly set-up disk (a copy-on-write overlay),
does its damage in a root shell, restarts, and is graded on the next boot:

  boots   a shell comes up with /persist from the disk, the seed on /usr and
          the current generation in place
  repair  no shell by itself; after `asta repair DISK --yes` from the live
          ISO (out/asta.iso), it boots, with what the case wrote to /persist
          still there

A case passes when the machine does what EXPECT says. `--list` prints the
cases; one or more names run only those.
"""
import os, subprocess, sys, time
# HERE is host/: the scripts these tests drive live there.
TESTS = os.path.dirname(os.path.abspath(__file__))
HERE = os.path.dirname(TESTS)
sys.path[:0] = [HERE, TESTS]
import asta
from upgrade_kit import Kit, FIRST_BOOT

ESP = "/boot/EFI"
JUNK = "head -c 65536 /dev/urandom"
# Take nearly all of /persist's free space at once (fallocate, syscall 285 on
# x86-64: no data is written), then write the rest until the disk is full.
FILL = ("perl -e 'open(F, \">\", \"/persist/fill\") or die; my @s = split \" \", `stat -f -c \"%f %S\" /persist`; "
        "syscall(285, fileno(F), 0, 0, int($s[0] * $s[1] * 0.99)) == 0 or die \"fallocate: $!\"' && "
        "dd if=/dev/zero of=/persist/fill2 bs=1M status=none; df -h /persist | tail -1")
# The disk's last sector, for the backup partition table.
LAST = "$(( $(cat /sys/block/vda/size) - 1 ))"

# A boot image the firmware loads (its header is whole) that then stops:
# garbage in the middle of the compressed kernel.
CRASH = f"dd if=/dev/urandom of={ESP}/asta/linux.efi bs=1k seek=3000 count=64 conv=notrunc,fsync status=none"
# These need several power cycles: AstaBoot gives an image three tries
# before it turns to the previous one.
POWER_CYCLES = {"kernel-crashes-with-previous": 4, "kernel-crashes": 4}

# The dd commands flush their own writes (conv=fsync): after wiping the seed
# there may be no sync program left to run, and the power is cut straight after.
# Switched off this many times while AstaBoot's menu is up, before the boot
# that's graded: that must not cost the boot image any of its tries.
INTERRUPTS = {"interrupted-boots": 4}
# More to check on the boot that's graded (exit status 0), beyond HEALTHY.
ON_NEWER = "! grep -q asta.previous-image=1 /proc/cmdline && grep -qx 'asta-boot 1 tries 3' /boot/EFI/asta/boot.txt"
ALSO = {
    "interrupted-boots": ON_NEWER,
    # Out of tries: this boot is the previous image, and says so on the console.
    "retry-newer-image": "grep -q asta.previous-image=1 /proc/cmdline",
}
# A command to run on that boot, a restart, and what must then be true.
THEN = {"retry-newer-image": ("asta boot retry", ON_NEWER)}
WARNING = "This is the boot image from before the last upgrade"

# name: (what it breaks, the damage, what the next boot must do)
CASES = {
    "upgrade-file-junk": ("upgrade.txt is garbage", f"{JUNK} > {ESP}/asta/upgrade.txt", "boots"),
    "generation-list-junk": ("generations.txt is garbage", f"{JUNK} > {ESP}/asta/generations.txt", "boots"),
    "generation-list-gone": ("generations.txt is deleted", f"rm -f {ESP}/asta/generations.txt", "boots"),
    "current-link-gone": ("/persist/current is deleted", "rm -f /persist/current", "boots"),
    "kernel-junk-with-previous": ("the boot image is garbage, the previous one is there",
                                  f"cp {ESP}/asta/linux.efi {ESP}/asta/linux.prev.efi && {JUNK} > {ESP}/asta/linux.efi", "boots"),
    "kernel-gone-with-previous": ("the boot image is deleted, the previous one is there",
                                  f"mv {ESP}/asta/linux.efi {ESP}/asta/linux.prev.efi", "boots"),
    "kernel-crashes-with-previous": ("the boot image loads but never comes up, the previous one is there",
                                     f"cp {ESP}/asta/linux.efi {ESP}/asta/linux.prev.efi && {CRASH}", "boots"),
    "interrupted-boots": ("switched off four times at the boot menu, the previous image is there",
                          f"cp {ESP}/asta/linux.efi {ESP}/asta/linux.prev.efi", "boots"),
    "retry-newer-image": ("the newer image is out of tries; then `asta boot retry`",
                          f"cp {ESP}/asta/linux.efi {ESP}/asta/linux.prev.efi && printf 'asta-boot 1 tries 0\\n' > {ESP}/asta/boot.txt", "boots"),
    "backup-table-wiped": ("the backup partition table is zeroed",
                           f"dd if=/dev/zero of=/dev/vda bs=512 seek=$(( {LAST} - 32 )) count=33 conv=notrunc,fsync status=none", "boots"),
    "primary-table-wiped": ("the primary partition table header is zeroed",
                            "dd if=/dev/zero of=/dev/vda bs=512 seek=1 count=1 conv=notrunc,fsync status=none", "boots"),
    "root-superblock-wiped": ("the root filesystem's first superblock is zeroed",
                              "dd if=/dev/zero of=$(awk '$2 == \"/persist\" {print $1}' /proc/mounts) bs=4096 count=1 conv=notrunc,fsync status=none", "boots"),
    "persist-full": ("/persist has no space left", FILL, "boots"),
    "kernel-junk": ("the only boot image is garbage", f"{JUNK} > {ESP}/asta/linux.efi", "repair"),
    "kernel-gone": ("the only boot image is deleted", f"rm -f {ESP}/asta/linux.efi", "repair"),
    "kernel-crashes": ("the only boot image loads but never comes up", CRASH, "repair"),
    "boot-filesystem-wiped": ("the boot partition's filesystem is zeroed (its first megabyte)",
                              "dd if=/dev/zero of=$(awk '$2 == \"/boot\" {print $1}' /proc/mounts) bs=1M count=1 conv=notrunc,fsync status=none", "repair"),
    "astaboot-gone": ("AstaBoot is deleted", f"rm -f {ESP}/BOOT/BOOTX64.EFI", "repair"),
    "seed-superblock-wiped": ("the seed partition's first superblock is zeroed",
                              "dd if=/dev/zero of=$(awk '$2 == \"/usr\" {print $1}' /proc/mounts) bs=4096 count=1 conv=notrunc,fsync status=none", "repair"),
}

# A healthy machine: /persist is the disk's (not RAM), the seed is on /usr,
# and the current generation's programs are there.
HEALTHY = ("grep -q ' /persist ext4 ' /proc/mounts && test -x /usr/bin/gcc && "
           "test -x /current/bin/asta-cli && asta upgrade --status >/dev/null")


def main():
    args = sys.argv[1:]
    if args == ["--list"]:
        for name, (what, _damage, expect) in CASES.items():
            print(f"{name:28} {expect:6} {what}")
        return
    names = args or list(CASES)
    unknown = [n for n in names if n not in CASES]
    if unknown:
        sys.exit(f"no such case: {' '.join(unknown)} (see --list)")

    if any(CASES[n][2] == "repair" for n in names):
        iso, image = os.path.join(asta.OUT, "asta.iso"), os.path.join(asta.OUT, "bzImage")
        if not os.path.exists(iso) or os.path.getmtime(iso) < os.path.getmtime(image):
            sys.exit("the repair cases need the live ISO of this build: run host/build-iso.sh first")
    kit = Kit("recovery")
    open(f"{kit.sets}/README", "w").write("the recovery test has no update sets\n")
    kit.pack_sets()
    try:
        print("== setting up the disk every case starts from")
        base = kit.disk
        kit.boot(0, FIRST_BOOT)
        out, code = kit.run(HEALTHY)
        assert code == 0, f"the fresh machine isn't healthy: {out[-300:]}"
        kit.restart_with("asta upgrade --reboot", timeout=120)
        for i, name in enumerate(names, 1):
            what, damage, expect = CASES[name]
            print(f"== {name}: {what}")
            kit.disk = f"{kit.d}/{name}.qcow2"
            subprocess.run(["qemu-img", "create", "-q", "-f", "qcow2", "-b", base, "-F", "qcow2", kit.disk], check=True)
            kit.boot(f"{i}a")
            # The marker is on disk before the damage: some damage takes the
            # tools away (a wiped seed has no sync to run afterwards).
            out, code = kit.run(f"echo {name} > /persist/KEEP-ME; sync; {damage}; sync; true")
            if code is None:
                kit.check(name, False, f"the damage never finished: {out}")
                kit.q.kill()
                continue
            # A machine this broken may not restart cleanly: cut the power.
            kit.q.kill()
            kit.q.wait()
            for cut in range(1, INTERRUPTS.get(name, 0) + 1):
                kit.boot(f"{i}x{cut}", timeout=120, must=False, until="Booting in")
                kit.q.kill()
                kit.q.wait()
            cycles = POWER_CYCLES.get(name, 1)
            for cycle in range(1, cycles + 1):
                up = kit.boot(f"{i}b{cycle}", timeout=240 if cycles == 1 else 90, must=False)
                if up or cycle == cycles:
                    break
                kit.q.kill()
                kit.q.wait()
            healthy = False
            if up:
                out, code = kit.run(HEALTHY + (" && " + ALSO[name] if name in ALSO else ""))
                healthy = code == 0
                if healthy and name in THEN:
                    command, after = THEN[name]
                    warned = WARNING in kit.con.text()
                    kit.run(command)
                    kit.restart_with("asta upgrade --reboot", timeout=120)
                    up = kit.boot(f"{i}r", timeout=240, must=False)
                    healthy = bool(up) and warned and kit.run(f"{HEALTHY} && {after}")[1] == 0
            got = "boots" if healthy else "degraded" if up else "dead"
            tail = kit.con.text()[-400:]
            kit.q.kill()
            kit.q.wait()
            if got == "dead" and expect == "repair":
                kit.boot_live(f"{i}c")
                out, code = kit.run("asta repair /dev/vda --yes", timeout=900)
                kit.run("sync")
                kit.q.kill()
                kit.q.wait()
                up = kit.boot(f"{i}d", timeout=240, must=False)
                kept = up and kit.run(f"{HEALTHY} && grep -qx {name} /persist/KEEP-ME")[1] == 0
                got = "repair" if code == 0 and kept else f"dead, then asta repair exit {code}, then {'no boot' if not up else 'not healthy'}"
                tail = out[-300:] + " ... " + kit.con.text()[-200:]
                kit.q.kill()
                kit.q.wait()
            print(f"   {got} (expected: {expect})")
            kit.check(name, got == expect, f"{got}, expected {expect}: {tail}")
    except AssertionError as e:
        kit.finish(len(names), str(e))
    kit.finish(len(names))


if __name__ == "__main__":
    main()
