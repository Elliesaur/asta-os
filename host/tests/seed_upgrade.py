"""Upgrades that bring a newer seed, end to end. One VM disk (a throwaway
copy of out/asta.qcow2), three boots. A test seed: this build's seed tree
plus a marker file (/usr/share/asta/test-seed), packed like seed/cache.sh
does and signed, under two made-up fingerprints F1 and F2, with a throwaway
key the VM accepts only because the host sets fw_cfg opt/asta/update-test.
Bundle b (version +5) names F1 and carries a boot image built to say so;
bundle c (+10) names F2 and has a junk kernel.

  boot 1: a seed whose manifest was tampered with is refused, /src
          untouched; then the upgrade to b fetches, checks and unpacks F1,
          rebuilds everything with it, and stages, while this system's /usr
          stays as it is;
  boot 2: the trial boot runs on F1 (unpacked on /persist/seeds), probation
          keeps it, and seeds no image needs are removed; then the upgrade to
          c (seed F2) stages;
  boot 3: c's kernel doesn't load, AstaBoot boots b's image, which gets F1
          again, not F2.

Run: host/test.sh seed-upgrade (after host/build.sh, with the seed built).
Logs: out/test-seed-upgrade-*.
"""
import hashlib, os, re, secrets, shutil, subprocess, sys, tempfile, time
# HERE is host/: the scripts these tests drive live there.
TESTS = os.path.dirname(os.path.abspath(__file__))
HERE = os.path.dirname(TESTS)
sys.path[:0] = [HERE, TESTS]
import asta
ROOT, OUT = asta.ROOT, asta.OUT
SEED_ROOT = os.path.join(ROOT, "build", "seed", "root")

d = tempfile.mkdtemp(prefix="asta-seed-upgrade-")
keygen = subprocess.check_output([os.path.join(ROOT, "seed", "host-keygen.sh")], text=True).strip()
subprocess.run([keygen, "-q", "-t", "mldsa44-ed25519", "-N", "", "-C", "asta-update-test", "-f", f"{d}/key"], check=True)
signer = " ".join(open(f"{d}/key.pub").read().split()[:2])
version_text = subprocess.check_output([os.path.join(HERE, "version.sh")], text=True)
base_version = int(re.search(r"^version (\d+)", version_text, re.M).group(1))
commit = re.search(r"^commit (\S+)", version_text, re.M).group(1)
F1 = hashlib.sha256(b"asta test seed 1").hexdigest()
F2 = hashlib.sha256(b"asta test seed 2").hexdigest()
OLD = hashlib.sha256(b"an old seed").hexdigest()

def sign(path, namespace):
    subprocess.run([keygen, "-Y", "sign", "-n", namespace, "-f", f"{d}/key", path], check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

print("== packing the test seed (this build's seed and a marker file)")
extra = f"{d}/extra"
os.makedirs(f"{extra}/usr/share/asta")
open(f"{extra}/usr/share/asta/test-seed", "w").write("the test seed\n")
os.makedirs(f"{d}/parts")
entries = [f"./{e}" for e in ("usr", "bin", "sbin", "lib", "lib64") if os.path.lexists(os.path.join(SEED_ROOT, e))]
tar = subprocess.Popen(["tar", "-C", SEED_ROOT, "--exclude=./usr/bin/claude", "--exclude=./usr/share/asta/seed-smoke.sh",
                        "--exclude=./usr/share/asta/seed-fingerprint", "--numeric-owner", "--owner=0", "--group=0", "-cf", "-", *entries,
                        "-C", extra, "./usr/share/asta/test-seed"], stdout=subprocess.PIPE)
zst = subprocess.Popen(["zstd", "-q", "-T0", "-3"], stdin=tar.stdout, stdout=subprocess.PIPE)
tar.stdout.close()
# Two parts at least, as a real seed has.
subprocess.run(["split", "-b", "400M", "-d", "-a", "2", "-", f"{d}/parts/asta-seed.tar.zst.part"], stdin=zst.stdout, check=True)
assert zst.wait() == 0 and tar.wait() == 0, "packing the test seed failed"
parts = sorted(os.listdir(f"{d}/parts"))

def seed_release(out, fp, tamper=False):
    os.makedirs(out)
    lines = ["asta-seed-manifest 1", f"fingerprint {fp}", "built 2026-12-05T00:00:00Z", "packages test"]
    for p in parts:
        src = f"{d}/parts/{p}"
        os.link(src, f"{out}/{p}")
        lines.append(f"part {p} {hashlib.sha256(open(src, 'rb').read()).hexdigest()} {os.path.getsize(src)}")
    open(f"{out}/manifest.txt", "w").write("\n".join(lines) + "\n")
    sign(f"{out}/manifest.txt", "asta-seed")
    if tamper:
        with open(f"{out}/manifest.txt", "a") as f:
            f.write("part asta-seed.tar.zst.part99 " + "0" * 64 + " 1\n")

print("== a boot image that says it's version {} on seed F1".format(base_version + 5))
open(f"{d}/version-b", "w").write(f"version {base_version + 5}\ncommit {commit}\nseed {F1}\n")
subprocess.run([os.path.join(HERE, "build-kernel.sh")], env=dict(os.environ, ASTA_TEST_VERSION=f"{d}/version-b", ASTA_TEST_KERNEL_OUT=f"{d}/linux-b.efi"),
               check=True, stdout=subprocess.DEVNULL)

def bundle(name, bump, seed, image=None, junk_kernel=False):
    out = f"{d}/sets/{name}"
    env = dict(os.environ, ASTA_UPDATE_OUT=out)
    args = ["make", "--test-bump", str(bump), "--test-seed", seed] + (["--test-image", image] if image else [])
    subprocess.run([os.path.join(HERE, "update-bundle.sh"), *args], env=env, check=True, stdout=subprocess.DEVNULL)
    if junk_kernel:
        with open(f"{out}/linux.efi", "wb") as f:
            f.write(b"not a kernel " * 4096)
        size = os.path.getsize(f"{out}/linux.efi")
        digest = hashlib.sha256(open(f"{out}/linux.efi", "rb").read()).hexdigest()
        text = open(f"{out}/manifest.txt").read()
        open(f"{out}/manifest.txt", "w").write(re.sub(r"^file linux\.efi .*$", f"file linux.efi {size} {digest}", text, flags=re.M))
    subprocess.run([os.path.join(HERE, "update-bundle.sh"), "sign", f"{d}/key"], env=env, check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    return out

print("== update bundles: b (+5, seed F1), c (+10, seed F2, junk kernel), and b with a tampered seed")
b = bundle("b", 5, F1, image=f"{d}/linux-b.efi")
seed_release(f"{b}/seed", F1)
c = bundle("c", 10, F2, junk_kernel=True)
seed_release(f"{c}/seed", F2)
shutil.copytree(b, f"{d}/sets/bads", symlinks=True, ignore=shutil.ignore_patterns("seed"))
seed_release(f"{d}/sets/bads/seed", F1, tamper=True)

# One tar (hard links keep the parts once), as a second read-only disk.
subprocess.run(["tar", "-cf", f"{d}/sets.tar", "-C", f"{d}/sets", "b", "c", "bads"], check=True)
disk = f"{d}/disk.qcow2"
subprocess.run(["qemu-img", "create", "-q", "-f", "qcow2", "-b", asta.FACTORY, "-F", "qcow2", disk], check=True)
log_path = os.path.join(OUT, "test-seed-upgrade-console.log")
open(log_path, "wb").close()
results = {}
EXPECTED = 11

def boot(n, answers=()):
    sock = f"{d}/ttyS0-{n}.sock"
    cmd = asta.qemu_command("image", secrets.token_hex(16), {"update-test": "1", "update-signer": signer},
                            console=f"socket,path={asta.qemu_arg(sock)},server=on,wait=on", disk=disk,
                            log=f"file,path={asta.qemu_arg(os.path.join(OUT, f'test-seed-upgrade-ttyS1-{n}.log'))}")
    cmd += ["-drive", f"if=virtio,format=raw,readonly=on,file={asta.qemu_arg(d + '/sets.tar')}"]
    q = subprocess.Popen(cmd, stdin=subprocess.DEVNULL, stdout=open(os.path.join(OUT, f"test-seed-upgrade-qemu-{n}.log"), "wb"), stderr=subprocess.STDOUT)
    con = asta.Console(sock, os.path.join(OUT, f"test-seed-upgrade-ttyS0-{n}.log"), q, list(answers), also=open(log_path, "ab"))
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

USR_IS = "cat /usr/share/asta/test-seed /usr/share/asta/seed-fingerprint && grep ' /usr ' /proc/self/mountinfo"

q = None
try:
    # ---- boot 1
    print("== boot 1: a tampered seed, then the upgrade to b with seed F1")
    q, con = boot(1, [("Coding agent [1]: ", "5\r"), ("Run it as root? [Y/n] ", "y\r"), ("[UTC]: ", "\r")])
    assert wait_for(con, "root@asta", 600), "no shell on boot 1"
    time.sleep(2)
    out, code = run(con, "tar -xf /dev/vdb -C /root && ls /root/b/seed", 600)
    assert code == 0, f"couldn't unpack the bundles in the VM: {out[-200:]}"
    out, code = run(con, "asta upgrade --from /root/bads; git -C /src rev-list --count HEAD; ls /persist/seeds 2>&1; asta upgrade --status", 600)
    check("a tampered seed is refused, /src untouched", "BAD SIGNATURE on the seed" in out and "no upgrade in progress" in out and F1 not in out.split("BAD SIGNATURE")[-1], out[-300:])
    out, code = run(con, "asta upgrade --from /root/b", 3600)
    check("the upgrade fetches and unpacks the seed, rebuilds with it, and stages", code == 0 and "seed {} is ready".format(F1[:16]) in out and "== building" in out and "Version {} is ready".format(base_version + 5) in out, out[-400:])
    out, code = run(con, f"! test -e /usr/share/asta/test-seed && test -e /persist/seeds/{F1}/usr/share/asta/test-seed && test \"$(cat /persist/seeds/{F1}/usr/share/asta/seed-fingerprint)\" = {F1} && ! ls -d /persist/seeds/.tmp-* 2>/dev/null && test \"$(cat /generations/2/seed)\" = {F1}")
    check("the running system's /usr is untouched; the new seed is complete; the generation was built with it", code == 0, out[-300:])
    # Leftovers for the clean-up after the upgrade is kept: an old seed and a broken unpack.
    run(con, f"mkdir -p /persist/seeds/{OLD}/usr /persist/seeds/.tmp-{OLD}")
    con.type("asta upgrade --reboot\r")
    try:
        q.wait(timeout=300)
    except subprocess.TimeoutExpired:
        q.kill()
        raise AssertionError("boot 1: asta upgrade --reboot didn't restart")

    # ---- boot 2
    print("== boot 2: the trial boot on seed F1, probation, then the upgrade to c (seed F2)")
    q, con = boot(2)
    assert wait_for(con, "root@asta", 600), "no shell on boot 2"
    time.sleep(2)
    out, code = run(con, USR_IS)
    check("the trial boot runs on the new seed", code == 0 and "the test seed" in out and F1 in out and f"/seeds/{F1}/usr" in out, out[-300:])
    done = False
    end = time.monotonic() + 900
    while time.monotonic() < end and not done:
        out, _ = run(con, "asta upgrade --status")
        done = "no upgrade in progress" in out
        if not done:
            time.sleep(15)
    check("probation keeps it; status names the unpacked seed", done and "unpacked on /persist/seeds" in out and F1[:16] in out, out[-300:])
    out, code = run(con, f"ls -a /persist/seeds; test -d /persist/seeds/{F1}/usr && ! test -e /persist/seeds/{OLD} && ! test -e /persist/seeds/.tmp-{OLD}")
    check("seeds no boot image needs are removed, the running one kept", code == 0, out[-300:])
    out, code = run(con, "cargo --version && rustc --version && cc --version | head -1")
    check("the toolchain runs from the new seed", code == 0 and "cargo" in out, out[-300:])
    con.type("asta upgrade --from /root/c --yes\r")
    try:
        q.wait(timeout=3600)
    except subprocess.TimeoutExpired:
        q.kill()
        raise AssertionError("boot 2: the upgrade to c never restarted the machine")
    check("the upgrade to c (seed F2) stages", "seed {} is ready".format(F2[:16]) in con.text() and "Version {} is ready".format(base_version + 10) in con.text(), con.text()[-300:])

    # ---- boot 3
    print("== boot 3: c's junk kernel; AstaBoot falls back to b's image, on seed F1")
    q, con = boot(3)
    assert wait_for(con, "root@asta", 600), "no shell on boot 3"
    time.sleep(2)
    out, code = run(con, USR_IS)
    check("the fallback image gets its own seed (F1), not F2", code == 0 and F1 in out and F2 not in out, out[-300:])
    shown = "didn't start, so this is still the previous version" in con.text()
    out, _ = run(con, "asta upgrade --status")
    check("the upgrade is undone and the console says so", shown and "no upgrade in progress" in out, out[-300:])
    out, code = run(con, f"ls /persist/seeds && test -d /persist/seeds/{F1}/usr")
    check("seed F1 is kept", code == 0, out[-300:])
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
    print(f"  {'PASS' if ok else 'FAIL'}  {name}" + ("" if ok else f"  [{why.strip()[-300:]!r}]"))
sys.exit(0 if len(results) == EXPECTED and all(ok for ok, _ in results.values()) else 1)
