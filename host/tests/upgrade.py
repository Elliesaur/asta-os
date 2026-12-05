"""In-place upgrades, end to end (asta upgrade). One VM disk (a throwaway
copy of out/asta.qcow2), three boots, update bundles made from this build
with host/update-bundle.sh make --test-bump and signed with a throwaway key
the VM accepts only because the host sets fw_cfg opt/asta/update-test:

  boot 1: a local commit in /src; a tampered bundle and an older one are
          refused; then the upgrade to version +5 stages and restarts;
  boot 2: AstaBoot tries the new image, probation keeps it: the new version,
          the local commit kept, the release's marker file, a merge commit,
          the old image kept as linux.prev.efi; then a local edit that
          conflicts with the next update (+10, whose kernel is junk): the
          upgrade stops on the conflict; resolved, --continue --release-image
          stages it with the release's boot image (local changes would
          otherwise build one here);
  boot 3: the junk kernel doesn't load, AstaBoot boots the old one, and the
          upgrade is undone (/src back as it was, nothing staged).

Run: host/test.sh upgrade (after host/build.sh). Logs: out/test-upgrade-*.
"""
import os, re, secrets, shutil, subprocess, sys, tempfile, time
# HERE is host/: the scripts these tests drive live there.
TESTS = os.path.dirname(os.path.abspath(__file__))
HERE = os.path.dirname(TESTS)
sys.path[:0] = [HERE, TESTS]
import asta
ROOT, OUT = asta.ROOT, asta.OUT

d = tempfile.mkdtemp(prefix="asta-upgrade-")
keygen = subprocess.check_output([os.path.join(ROOT, "seed", "host-keygen.sh")], text=True).strip()
subprocess.run([keygen, "-q", "-t", "mldsa44-ed25519", "-N", "", "-C", "asta-update-test", "-f", f"{d}/key"], check=True)
signer = " ".join(open(f"{d}/key.pub").read().split()[:2])
base_version = int(re.search(r"^version (\d+)", subprocess.check_output([os.path.join(HERE, "version.sh")], text=True), re.M).group(1))

def bundle(name, bump, junk_kernel=False):
    out = f"{d}/{name}"
    env = dict(os.environ, ASTA_UPDATE_OUT=out)
    subprocess.run([os.path.join(HERE, "update-bundle.sh"), "make", "--test-bump", str(bump)], env=env, check=True, stdout=subprocess.DEVNULL)
    if junk_kernel:
        with open(f"{out}/linux.efi", "wb") as f:
            f.write(b"not a kernel " * 4096)
        size = os.path.getsize(f"{out}/linux.efi")
        digest = subprocess.check_output(["sha256sum", f"{out}/linux.efi"], text=True).split()[0]
        text = open(f"{out}/manifest.txt").read()
        text = re.sub(r"^file linux\.efi .*$", f"file linux.efi {size} {digest}", text, flags=re.M)
        open(f"{out}/manifest.txt", "w").write(text)
    subprocess.run([os.path.join(HERE, "update-bundle.sh"), "sign", f"{d}/key"], env=env, check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    return out

print("== update bundles (version {} + 5, + 10 with a junk kernel, - 50; and a tampered one)".format(base_version))
sets = {"b": bundle("b", 5), "c": bundle("c", 10, junk_kernel=True), "old": bundle("old", -50)}
shutil.copytree(sets["b"], f"{d}/bad")
with open(f"{d}/bad/manifest.txt", "a") as f:
    f.write("file linux.efi 1 " + "0" * 64 + "\n")
sets["bad"] = f"{d}/bad"

# All of them in one tar, attached as a second read-only disk (/dev/vdb):
# fw_cfg reads a byte at a time, far too slow for megabytes.
subprocess.run(["tar", "-cf", f"{d}/sets.tar", "-C", d, "b", "c", "old", "bad"], check=True)
disk = f"{d}/disk.qcow2"
subprocess.run(["qemu-img", "create", "-q", "-f", "qcow2", "-b", asta.FACTORY, "-F", "qcow2", disk], check=True)
log_path = os.path.join(OUT, "test-upgrade-console.log")
open(log_path, "wb").close()
results = {}

def boot(n, answers=()):
    sock = f"{d}/ttyS0-{n}.sock"
    cmd = asta.qemu_command("image", secrets.token_hex(16), {"update-test": "1", "update-signer": signer},
                            console=f"socket,path={asta.qemu_arg(sock)},server=on,wait=on", disk=disk,
                            log=f"file,path={asta.qemu_arg(os.path.join(OUT, f'test-upgrade-ttyS1-{n}.log'))}")
    cmd += ["-drive", f"if=virtio,format=raw,readonly=on,file={asta.qemu_arg(d + '/sets.tar')}"]
    q = subprocess.Popen(cmd, stdin=subprocess.DEVNULL, stdout=open(os.path.join(OUT, f"test-upgrade-qemu-{n}.log"), "wb"), stderr=subprocess.STDOUT)
    con = asta.Console(sock, os.path.join(OUT, f"test-upgrade-ttyS0-{n}.log"), q, list(answers), also=open(log_path, "ab"))
    return q, con

counter = [0]
def run(con, command, timeout=120):
    """Type a command at the shell; its output and exit code."""
    counter[0] += 1
    tag = f"END{counter[0]}X"
    start = len(con.text())
    con.type(f"{command}; echo {tag}-$?-\r")
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        m = re.search(rf"{tag}-(\d+)-", con.text()[start:])
        if m:
            return con.text()[start:start + m.start()], int(m.group(1))
        time.sleep(0.5)
    return con.text()[start:], None

def wait_for(con, text, timeout):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        if text in con.text():
            return True
        time.sleep(0.5)
    return False

def check(name, ok, detail=""):
    results[name] = (bool(ok), detail)

try:
    # ---- boot 1
    print("== boot 1: first boot, a local commit, refusals, the upgrade")
    q, con = boot(1, [("Coding agent [1]: ", "5\r"), ("Run it as root? [Y/n] ", "y\r"), ("[UTC]: ", "\r")])
    assert wait_for(con, "root@asta", 600), "no shell on boot 1"
    time.sleep(2)
    out, code = run(con, "tar -xf /dev/vdb -C /root && ls /root/b", 300)
    assert code == 0, f"couldn't unpack the bundles in the VM: {out[-200:]}"
    run(con, "echo local > /src/LOCAL-CHANGE && git -C /src add -A && git -C /src -c user.name=t -c user.email=t@t commit -qm 'a local change'")
    out, code = run(con, "asta upgrade --from /root/bad")
    check("a tampered bundle is refused", code not in (0, None) and "BAD SIGNATURE" in out, out[-200:])
    out, code = run(con, "asta upgrade --from /root/old")
    check("an older version is refused", code not in (0, None) and "nothing newer" in out, out[-200:])
    con.type("asta upgrade --from /root/b --yes\r")
    try:
        q.wait(timeout=3600)   # gen build inside, then a restart: QEMU exits (-no-reboot)
    except subprocess.TimeoutExpired:
        q.kill()
        raise AssertionError("boot 1: the upgrade never restarted the machine")
    check("the upgrade stages and restarts", "Version {} is ready".format(base_version + 5) in con.text(), con.text()[-300:])

    # ---- boot 2
    print("== boot 2: the trial boot, probation, then a conflicting update")
    q, con = boot(2)
    assert wait_for(con, "root@asta", 600), "no shell on boot 2"
    time.sleep(2)
    done = False
    end = time.monotonic() + 900
    while time.monotonic() < end and not done:
        out, _ = run(con, "asta upgrade --status")
        done = "no upgrade in progress" in out
        if not done:
            time.sleep(15)
    out, _ = run(con, "cat /persist/asta/upgrade/result")
    check("probation keeps the upgrade", done and f"upgraded to version {base_version + 5}" in out, out[-200:])
    out, code = run(con, "ls /src/LOCAL-CHANGE /src/UPGRADE-TEST && git -C /src log --format=%s | grep -c 'Upgrade to Asta version'")
    check("the local commit and the release are both in /src", code == 0, out[-200:])
    out, code = run(con, "ls /boot/EFI/asta/linux.prev.efi && ! ls /boot/EFI/asta/upgrade.txt /boot/EFI/asta/linux.next.efi 2>/dev/null")
    check("the new image is the boot image, the old one kept", code == 0, out[-200:])
    run(con, "echo mine > /src/UPGRADE-TEST && git -C /src -c user.name=t -c user.email=t@t commit -qam 'a local edit'")
    out, code = run(con, "asta upgrade --from /root/c")
    check("a conflict stops the upgrade", code == 1 and "UPGRADE-TEST" in out and "--continue" in out, out[-300:])
    # --release-image: this machine has local changes, so the upgrade would build
    # its own boot image; this boot is about the release's (junk) one failing.
    con.type("git -C /src checkout --theirs UPGRADE-TEST && git -C /src add UPGRADE-TEST && asta upgrade --continue --yes --release-image\r")
    try:
        q.wait(timeout=3600)
    except subprocess.TimeoutExpired:
        q.kill()
        raise AssertionError("boot 2: the resolved upgrade never restarted the machine")
    check("--continue after resolving stages it", "Version {} is ready".format(base_version + 10) in con.text(), con.text()[-300:])

    # ---- boot 3
    print("== boot 3: the junk kernel; AstaBoot falls back")
    q, con = boot(3)
    assert wait_for(con, "root@asta", 600), "no shell on boot 3"
    time.sleep(2)
    # The console shows the outcome once, at its first session (then the file is gone).
    out, _ = run(con, "asta upgrade --status")
    shown = "didn't start, so this is still the previous version" in con.text()
    check("the old image boots, the upgrade is undone, and the console says so", shown and "no upgrade in progress" in out, out[-300:])
    out, code = run(con, "test \"$(cat /src/UPGRADE-TEST)\" = mine && ! ls /boot/EFI/asta/upgrade.txt /boot/EFI/asta/linux.next.efi 2>/dev/null")
    check("/src is as it was before it", code == 0, out[-200:])
    q.kill()
except AssertionError as e:
    results[f"setup: {e}"] = (False, "")
finally:
    try:
        q.kill()
    except Exception:
        pass
    shutil.rmtree(d, ignore_errors=True)

print("\n=== results")
for name, (ok, why) in results.items():
    print(f"  {'PASS' if ok else 'FAIL'}  {name}" + ("" if ok else f"  [{why.strip()[-200:]!r}]"))
sys.exit(0 if len(results) == 10 and all(ok for ok, _ in results.values()) else 1)
