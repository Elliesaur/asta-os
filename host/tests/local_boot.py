"""The agent rebuilds its own boot image (kernel, init, trusted core,
boot/rootfs) inside Asta: gen build --boot, and upgrades of a machine that
changed its system source. One VM disk, five boots. The kernel's objtool
needs libelf on /usr, so the machine first takes an upgrade (b) to a test
seed that has it (ASTA_TEST_SEED_ROOT: a seed tree with libelf; the
default, build/seed/root, has it once seed 56d37ae7 or later is built).

  boot 1: the upgrade to b (seed with libelf);
  boot 2: b kept; a change to init and to boot/rootfs, then gen build
          --boot builds the boot image in the VM and stages it;
  boot 3: the trial boot runs the image built here; gen reject;
  boot 4: the previous image is back, /src as it was, the attempt on
          failed/gen-N; then a local commit to boot/rootfs and an upgrade (c)
          whose release boot image is junk: it must build its own;
  boot 5: the upgrade's image built here runs, with the local change.

Run: host/test.sh local-boot (after host/build.sh). Logs: out/test-local-boot-*.
"""
import shutil
import glob, os, sys
TESTS = os.path.dirname(os.path.abspath(__file__))
sys.path[:0] = [os.path.dirname(TESTS), TESTS]
from upgrade_kit import Kit, fingerprint, FIRST_BOOT, ROOT

seed_root = os.environ.get("ASTA_TEST_SEED_ROOT", os.path.join(ROOT, "build", "seed", "root"))
assert os.path.exists(os.path.join(seed_root, "usr", "include", "gelf.h")), f"{seed_root} has no libelf (set ASTA_TEST_SEED_ROOT)"
k = Kit("local-boot")
F1 = fingerprint("asta local-boot test seed")
EXPECTED = 9

print("== a test seed with libelf, a boot image on it, bundles b (+5, that seed) and c (+10, junk boot image)")
k.pack_seed(seed_root)
image_b = k.boot_image("b", k.version + 5, F1)
b = k.bundle("b", 5, F1, image=image_b)
k.seed_release(f"{b}/seed", F1)
c = k.bundle("c", 10, F1, junk_kernel=True)
os.makedirs(f"{k.sets}/dl")
for t in glob.glob(os.path.join(ROOT, "build", "dl", "linux-*.tar.xz")):
    # A copy, not a link: the temporary folder may be on another filesystem.
    shutil.copyfile(t, f"{k.sets}/dl/{os.path.basename(t)}")
k.pack_sets()

error = None
try:
    print("== boot 1: the upgrade to the seed with libelf")
    k.boot(1, FIRST_BOOT)
    out, code = k.run("tar -xf /dev/vdb -C /root && mkdir -p /persist/build/dl && cp /root/dl/* /persist/build/dl/", 600)
    assert code == 0, f"couldn't unpack the test files in the VM: {out[-200:]}"
    k.restart_with("asta upgrade --from /root/b --yes", what="boot 1's upgrade")

    print("== boot 2: gen build --boot")
    k.boot(2)
    out = k.wait_upgrade_settled()
    k.check("the upgrade to the seed with libelf is kept", out is not None and "upgraded to version" in out, (out or "")[-300:])
    pre, _ = k.run("git -C /src rev-parse HEAD")
    pre = pre.strip().splitlines()[-1] if pre.strip() else ""
    out, code = k.run("sed -i 's/log(\"init up\");/log(\"init up, built here\");/' /src/init/src/main.rs && echo ASTA_LOCAL_BOOT_TEST=1 >> /src/boot/rootfs/etc/os-release && grep -c 'built here' /src/init/src/main.rs")
    assert code == 0, f"couldn't edit /src: {out[-200:]}"
    out, code = k.run("gen build --boot -m 'a boot image built here'", 5400)
    k.check("gen build --boot builds the kernel and core in the VM and stages them", code == 0 and "is ready" in out and os.path.exists(k.ttys1), out[-400:])
    post, _ = k.run("git -C /src rev-parse HEAD; asta upgrade --status")
    k.restart_with("asta upgrade --reboot", timeout=300, what="boot 2")

    print("== boot 3: the trial boot of the image built here, then gen reject")
    k.boot(3)
    out, code = k.run("grep ASTA_LOCAL_BOOT_TEST /etc/os-release && grep 'built-here' /etc/asta/version && asta upgrade --status")
    log = open(k.ttys1, errors="replace").read()
    k.check("the trial boot runs the image built here (its init, its rootfs)", code == 0 and "init up, built here" in log and "is on probation" in out, out[-300:])
    k.restart_with("gen reject", timeout=300, what="boot 3's rejection")

    print("== boot 4: back to the previous image; then an upgrade on a machine with local changes")
    k.boot(4)
    out, code = k.run(f"! grep ASTA_LOCAL_BOOT_TEST /etc/os-release && test \"$(git -C /src rev-parse HEAD)\" = {pre} && git -C /src rev-parse failed/gen-3 && ! ls /boot/EFI/asta/linux.next.efi 2>/dev/null")
    k.check("the previous image is back, /src as it was, the attempt kept on failed/gen-3", code == 0 and "init up, built here" not in open(k.ttys1, errors="replace").read(), out[-300:])
    k.check("the console says it was rolled back", "was rolled back" in k.con.text(), k.con.text()[-300:])
    out, code = k.run("echo ASTA_LOCAL_UPGRADE_TEST=1 >> /src/boot/rootfs/etc/os-release && git -C /src -c user.name=t -c user.email=t@t commit -qam 'a local change to the boot image'")
    assert code == 0, f"couldn't commit a local change: {out[-200:]}"
    out, code = k.run("asta upgrade --from /root/c", 5400)
    k.check("the upgrade builds this machine's own boot image (the release's is junk)", code == 0 and "boot image is built here" in out and "Version {} is ready".format(k.version + 10) in out, out[-400:])
    k.restart_with("asta upgrade --reboot", timeout=300, what="boot 4")

    print("== boot 5: the upgrade's image built here")
    k.boot(5)
    out, code = k.run(f"grep ASTA_LOCAL_UPGRADE_TEST /etc/os-release && grep -x 'version {k.version + 10}' /etc/asta/version && grep built-here /etc/asta/version")
    k.check("the upgraded image is this machine's own build, with its change", code == 0, out[-300:])
    out = k.wait_upgrade_settled()
    k.check("probation keeps it", out is not None and f"upgraded to version {k.version + 10}" in out, (out or "")[-300:])
    out, code = k.run("cat /usr/share/asta/test-seed")
    k.check("still on the seed with libelf", code == 0, out[-200:])
except AssertionError as e:
    error = str(e)
k.finish(EXPECTED, error)
