"""Shared pieces of the upgrade tests (seed_upgrade.py,
local_boot.py): a throwaway signing key the VM trusts only in tests
(fw_cfg opt/asta/update-test), test seeds, test boot images, update bundles,
and a VM driven over its serial console."""
import hashlib, os, re, secrets, shutil, subprocess, sys, tempfile, time
# HERE is host/: the scripts these tests drive live there.
TESTS = os.path.dirname(os.path.abspath(__file__))
HERE = os.path.dirname(TESTS)
sys.path[:0] = [HERE, TESTS]
import asta
ROOT, OUT = asta.ROOT, asta.OUT
FIRST_BOOT = [("Coding agent [1]: ", "5\r"), ("Run it as root? [Y/n] ", "y\r"), ("[UTC]: ", "\r")]


def fingerprint(name):
    return hashlib.sha256(name.encode()).hexdigest()


class Kit:
    def __init__(self, name):
        self.name = name
        self.d = tempfile.mkdtemp(prefix=f"asta-{name}-")
        self.keygen = subprocess.check_output([os.path.join(ROOT, "seed", "host-keygen.sh")], text=True).strip()
        subprocess.run([self.keygen, "-q", "-t", "mldsa44-ed25519", "-N", "", "-C", "asta-update-test", "-f", f"{self.d}/key"], check=True)
        self.signer = " ".join(open(f"{self.d}/key.pub").read().split()[:2])
        text = subprocess.check_output([os.path.join(HERE, "version.sh")], text=True)
        self.version = int(re.search(r"^version (\d+)", text, re.M).group(1))
        self.commit = re.search(r"^commit (\S+)", text, re.M).group(1)
        self.sets = f"{self.d}/sets"
        os.makedirs(self.sets)
        self.parts = None
        self.results = {}
        self.counter = 0
        self.q = None
        self.disk = f"{self.d}/disk.qcow2"
        subprocess.run(["qemu-img", "create", "-q", "-f", "qcow2", "-b", asta.FACTORY, "-F", "qcow2", self.disk], check=True)
        self.log_path = os.path.join(OUT, f"test-{name}-console.log")
        open(self.log_path, "wb").close()

    def sign(self, path, namespace):
        subprocess.run([self.keygen, "-Y", "sign", "-n", namespace, "-f", f"{self.d}/key", path], check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

    def pack_seed(self, seed_root):
        """A test seed: seed_root's tree and a marker file, packed as seed/cache.sh does (two parts at least)."""
        extra = f"{self.d}/extra"
        os.makedirs(f"{extra}/usr/share/asta")
        open(f"{extra}/usr/share/asta/test-seed", "w").write("the test seed\n")
        os.makedirs(f"{self.d}/parts")
        entries = [f"./{e}" for e in ("usr", "bin", "sbin", "lib", "lib64") if os.path.lexists(os.path.join(seed_root, e))]
        tar = subprocess.Popen(["tar", "-C", seed_root, "--exclude=./usr/bin/claude", "--exclude=./usr/share/asta/seed-smoke.sh",
                                "--exclude=./usr/share/asta/seed-fingerprint", "--numeric-owner", "--owner=0", "--group=0", "-cf", "-", *entries,
                                "-C", extra, "./usr/share/asta/test-seed"], stdout=subprocess.PIPE)
        zst = subprocess.Popen(["zstd", "-q", "-T0", "-3"], stdin=tar.stdout, stdout=subprocess.PIPE)
        tar.stdout.close()
        subprocess.run(["split", "-b", "400M", "-d", "-a", "2", "-", f"{self.d}/parts/asta-seed.tar.zst.part"], stdin=zst.stdout, check=True)
        assert zst.wait() == 0 and tar.wait() == 0, "packing the test seed failed"
        self.parts = sorted(os.listdir(f"{self.d}/parts"))

    def seed_release(self, out, fp, tamper=False):
        """The signed seed release for fingerprint fp (the packed parts, hard-linked)."""
        os.makedirs(out)
        lines = ["asta-seed-manifest 1", f"fingerprint {fp}", "built 2026-12-05T00:00:00Z", "packages test"]
        for p in self.parts:
            src = f"{self.d}/parts/{p}"
            os.link(src, f"{out}/{p}")
            lines.append(f"part {p} {hashlib.sha256(open(src, 'rb').read()).hexdigest()} {os.path.getsize(src)}")
        open(f"{out}/manifest.txt", "w").write("\n".join(lines) + "\n")
        self.sign(f"{out}/manifest.txt", "asta-seed")
        if tamper:
            with open(f"{out}/manifest.txt", "a") as f:
                f.write("part asta-seed.tar.zst.part99 " + "0" * 64 + " 1\n")

    def boot_image(self, name, version, seed):
        """A boot image of this build that says it's `version` on `seed`."""
        open(f"{self.d}/version-{name}", "w").write(f"version {version}\ncommit {self.commit}\nseed {seed}\n")
        out = f"{self.d}/linux-{name}.efi"
        subprocess.run([os.path.join(HERE, "build-kernel.sh")], env=dict(os.environ, ASTA_TEST_VERSION=f"{self.d}/version-{name}", ASTA_TEST_KERNEL_OUT=out),
                       check=True, stdout=subprocess.DEVNULL)
        return out

    def bundle(self, name, bump, seed, image=None, junk_kernel=False):
        out = f"{self.sets}/{name}"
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
        subprocess.run([os.path.join(HERE, "update-bundle.sh"), "sign", f"{self.d}/key"], env=env, check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        return out

    def pack_sets(self):
        """Everything in sets/ as one tar (hard links kept once), the VM's second disk (/dev/vdb)."""
        subprocess.run(["tar", "-cf", f"{self.d}/sets.tar", "-C", self.sets, *sorted(os.listdir(self.sets))], check=True)

    # ---- the VM
    def boot(self, n, answers=(), timeout=600, must=True, until="root@asta", direct=False):
        """Start the VM and wait for a shell (or for the text `until`). With
        must=False a machine that never gets there is a result, not an error:
        returns whether it did. `direct`: an ordinary network, no egress proxy."""
        sock = f"{self.d}/ttyS0-{n}.sock"
        self.ttys1 = os.path.join(OUT, f"test-{self.name}-ttyS1-{n}.log")
        cmd = asta.qemu_command("image", secrets.token_hex(16), {"update-test": "1", "update-signer": self.signer},
                                console=f"socket,path={asta.qemu_arg(sock)},server=on,wait=on", disk=self.disk,
                                log=f"file,path={asta.qemu_arg(self.ttys1)}", direct=direct)
        if os.path.exists(self.d + "/sets.tar"):
            cmd += ["-drive", f"if=virtio,format=raw,readonly=on,file={asta.qemu_arg(self.d + '/sets.tar')}"]
        self.q = subprocess.Popen(cmd, stdin=subprocess.DEVNULL, stdout=open(os.path.join(OUT, f"test-{self.name}-qemu-{n}.log"), "wb"), stderr=subprocess.STDOUT)
        self.con = asta.Console(sock, os.path.join(OUT, f"test-{self.name}-ttyS0-{n}.log"), self.q, list(answers), also=open(self.log_path, "ab"))
        up = self.wait_for(until, timeout)
        assert up or not must, f"no shell on boot {n}"
        time.sleep(2)
        return self.con if must else up

    def boot_live(self, n, answers=FIRST_BOOT, timeout=600):
        """Start the VM from the live ISO (out/asta.iso), this kit's disk attached as /dev/vda."""
        sock = f"{self.d}/ttyS0-{n}.sock"
        self.ttys1 = os.path.join(OUT, f"test-{self.name}-ttyS1-{n}.log")
        cmd = asta.qemu_command("iso", secrets.token_hex(16), {}, console=f"socket,path={asta.qemu_arg(sock)},server=on,wait=on",
                                disk=self.disk, log=f"file,path={asta.qemu_arg(self.ttys1)}")
        self.q = subprocess.Popen(cmd, stdin=subprocess.DEVNULL, stdout=open(os.path.join(OUT, f"test-{self.name}-qemu-{n}.log"), "wb"), stderr=subprocess.STDOUT)
        self.con = asta.Console(sock, os.path.join(OUT, f"test-{self.name}-ttyS0-{n}.log"), self.q, list(answers), also=open(self.log_path, "ab"))
        assert self.wait_for("root@asta", timeout), f"no shell on the live ISO (boot {n})"
        time.sleep(2)
        return self.con

    def run(self, command, timeout=120):
        """Type a command at the shell; its output and exit code."""
        self.counter += 1
        tag = f"END{self.counter}X"
        start = len(self.con.text())
        self.con.type(f"{command}; echo {tag}-$?-\r")
        end = time.monotonic() + timeout
        while time.monotonic() < end:
            m = re.search(rf"{tag}-(\d+)-", self.con.text()[start:])
            if m:
                return self.con.text()[start:start + m.start()], int(m.group(1))
            time.sleep(0.5)
        return self.con.text()[start:], None

    def wait_for(self, text, timeout):
        end = time.monotonic() + timeout
        while time.monotonic() < end:
            if text in self.con.text():
                return True
            time.sleep(0.5)
        return False

    def restart_with(self, command, timeout=3600, what="the machine"):
        """Type a command that ends in a restart; wait for QEMU to exit (-no-reboot)."""
        self.con.type(command + "\r")
        try:
            self.q.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            self.q.kill()
            raise AssertionError(f"{what} never restarted")

    def wait_upgrade_settled(self, timeout=900):
        end = time.monotonic() + timeout
        while time.monotonic() < end:
            out, _ = self.run("asta upgrade --status")
            if "no upgrade in progress" in out:
                return out
            time.sleep(15)
        return None

    def check(self, name, ok, detail=""):
        self.results[name] = (bool(ok), detail)

    def finish(self, expected, error=None):
        if error:
            self.results[f"setup: {error}"] = (False, "")
        try:
            self.q.kill()
        except Exception:
            pass
        shutil.rmtree(self.d, ignore_errors=True)
        print("\n=== results")
        for name, (ok, why) in self.results.items():
            print(f"  {'PASS' if ok else 'FAIL'}  {name}" + ("" if ok else f"  [{why.strip()[-300:]!r}]"))
        sys.exit(0 if len(self.results) == expected and all(ok for ok, _ in self.results.values()) else 1)
