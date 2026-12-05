#!/usr/bin/env python3
"""Host-side runner for Asta: preflight checks, running the VM, and the basic test.

  asta.py preflight            check host tools
  asta.py run [--dev] [...]    boot Asta interactively (Ctrl-A X quits QEMU)
  asta.py test [--model M]     the basic test: boots, checks, grades on the host

The VM never grades itself. It reports raw facts as JSON lines on the asta.ctl
virtio-serial port, tagged with a random run code; this script compares them
and answers each check with pass, retry or fail.
"""

import argparse
import json
import os
import re
import secrets
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
OUT = os.path.join(ROOT, "out")
KEYPROXY = os.path.join(ROOT, "host", "keyproxy.py")
EGRESS = os.path.join(ROOT, "host", "egress.py")
API_ADDR, API_PORT = "10.0.2.100", 8080
EGRESS_ADDR, EGRESS_PORT = "10.0.2.101", 3128
# The console session's terminal in tests: ttyS0, char major 4, minor 64
# (/proc/PID/stat's tty_nr is major << 8 | minor for minors under 256).
TTYS0_TTY_NR = (4 << 8) | 64
TEST_TIMEZONE = "Australia/Sydney"
MAX_FACT_BYTES = 1024 * 1024
# Number of "check" lines in seed/smoke.sh; the seed check needs all of them.
SEED_CHECKS = sum(1 for l in open(os.path.join(ROOT, "seed", "smoke.sh")) if l.startswith("check "))

OVMF_DIRS = ["/usr/share/OVMF", "/usr/share/edk2/x64", "/usr/share/edk2-ovmf/x64",
             "/usr/share/edk2/ovmf", "/usr/share/qemu", "/usr/share/ovmf"]
OVMF_CODE = ["OVMF_CODE_4M.fd", "OVMF_CODE.fd", "OVMF_CODE.4m.fd", "edk2-x86_64-code.fd"]
OVMF_VARS = ["OVMF_VARS_4M.fd", "OVMF_VARS.fd", "OVMF_VARS.4m.fd", "edk2-i386-vars.fd"]


def find_ovmf():
    for d in OVMF_DIRS:
        for code, vars_ in zip(OVMF_CODE, OVMF_VARS):
            c, v = os.path.join(d, code), os.path.join(d, vars_)
            if os.path.exists(c) and os.path.exists(v):
                return c, v
    return None, None


def kvm_usable():
    return os.access("/dev/kvm", os.R_OK | os.W_OK)


# ------------------------------------------------------------------ preflight

def preflight(_args=None):
    """Check the build machine. Every hint names the package on Debian/Ubuntu,
    Fedora and Arch; host/install-deps.sh installs them all."""
    problems = []

    def need(cmd, debian, fedora, arch, why):
        if not shutil.which(cmd):
            problems.append(f"missing {cmd} ({why}): Debian/Ubuntu {debian}, Fedora {fedora}, Arch {arch}")

    # Compilers and build tools (kernel, seed toolchain, Doom's engine).
    need("gcc", "build-essential", "gcc", "base-devel", "C compiler")
    need("g++", "build-essential", "gcc-c++", "base-devel", "C++ compiler: the seed builds GCC")
    need("make", "build-essential", "make", "base-devel", "make")
    for cmd, why in (("flex", "kernel"), ("bison", "kernel"), ("bc", "kernel"), ("m4", "seed: GMP"),
                     ("perl", "kernel, seed")):
        need(cmd, cmd, cmd, cmd, why)
    need("awk", "mawk or gawk", "gawk", "gawk", "build scripts")
    need("python3", "python3", "python3", "python", "the host tools (asta.py, keyproxy, egress)")
    need("git", "git", "git", "git", "the source repository inside Asta")
    need("curl", "curl", "curl", "curl", "downloads (kernel, seed sources, Freedoom)")
    need("xz", "xz-utils", "xz", "xz", "unpacking sources")
    need("bzip2", "bzip2", "bzip2", "bzip2", "unpacking sources")
    need("zstd", "zstd", "zstd", "zstd", "prebuilt seeds")
    need("patch", "patch", "patch", "patch", "the seed: bash's official patches")
    need("gpg", "gnupg", "gnupg2", "gnupg", "checking the sources' upstream signatures")
    # Disk images and the live ISO.
    need("unshare", "util-linux", "util-linux", "util-linux", "seed build, images without root")
    need("sfdisk", "fdisk", "util-linux", "util-linux", "partitioning the disk image")
    need("mkfs.vfat", "dosfstools", "dosfstools", "dosfstools", "the EFI partition")
    need("mcopy", "mtools", "mtools", "mtools", "filling the EFI partition")
    need("mkfs.ext4", "e2fsprogs", "e2fsprogs", "e2fsprogs", "root and seed partitions")
    need("mksquashfs", "squashfs-tools", "squashfs-tools", "squashfs-tools", "the live ISO")
    need("xorriso", "xorriso", "xorriso", "libisoburn", "the live ISO")
    if not shutil.which("ip"):
        print("note: no ip command (Debian/Ubuntu iproute2, Fedora iproute, Arch iproute2); the egress proxy"
              " reads the host's networks from /proc instead")
    # QEMU and firmware.
    need("qemu-system-x86_64", "qemu-system-x86", "qemu-system-x86-core", "qemu-system-x86", "running Asta")
    need("qemu-img", "qemu-utils", "qemu-img", "qemu-img", "disk images")
    if find_ovmf()[0] is None:
        problems.append("missing OVMF UEFI firmware: Debian/Ubuntu ovmf, Fedora edk2-ovmf, Arch edk2-ovmf")

    def compiles(source, flags):
        cmd = f"printf '%s\\n' '{source}' | gcc {flags} -x c - -o /dev/null >/dev/null 2>&1"
        return shutil.which("gcc") is not None and subprocess.run(["sh", "-c", cmd]).returncode == 0

    if shutil.which("gcc") and subprocess.run(["sh", "-c", "echo '#include <libelf.h>' | gcc -E - >/dev/null 2>&1"]).returncode != 0:
        problems.append("missing libelf headers (kernel build): Debian/Ubuntu libelf-dev, Fedora elfutils-libelf-devel, Arch libelf")
    if shutil.which("gcc") and not compiles("int main(void){return 0;}", "-static"):
        problems.append("can't link static C programs (Doom's engine): Debian/Ubuntu libc6-dev (build-essential), Fedora glibc-static, Arch glibc")
    # Rust, from rustup, with the two targets Asta builds for.
    if not shutil.which("cargo"):
        problems.append("missing cargo: install Rust from https://rustup.rs (then open a new shell)")
    elif not shutil.which("rustup"):
        problems.append("Rust isn't from rustup, which Asta needs for its musl and UEFI targets: https://rustup.rs")
    else:
        targets = subprocess.run(["rustup", "target", "list", "--installed"], capture_output=True, text=True).stdout
        for target in ("x86_64-unknown-linux-musl", "x86_64-unknown-uefi"):
            if target not in targets:
                problems.append(f"missing Rust target: rustup target add {target}")
    # The seed build (and image building without root) use unprivileged user namespaces.
    if shutil.which("unshare") and subprocess.run(["unshare", "--map-root-user", "true"], capture_output=True).returncode != 0:
        problems.append("unprivileged user namespaces are blocked (the seed build needs them). On Ubuntu 23.10 or newer: "
                        "sudo sysctl kernel.apparmor_restrict_unprivileged_userns=0 (add it to /etc/sysctl.d to keep it); "
                        "elsewhere check kernel.unprivileged_userns_clone=1 and user.max_user_namespaces")
    free_gb = shutil.disk_usage(ROOT).free / 1e9
    if free_gb < 30:
        print(f"note: {free_gb:.0f} GB free here; a full build (seed included) needs about 30 GB")
    if not kvm_usable():
        print("note: /dev/kvm isn't usable, so QEMU will use slow software emulation"
              " (enable virtualisation, and add yourself to the kvm group: sudo usermod -aG kvm $USER)")
    if problems:
        print("\n".join(problems))
        print("\nhost/install-deps.sh installs all of these (Debian/Ubuntu, Fedora, Arch).")
        return 1
    print("preflight: all host tools present")
    return 0


# ------------------------------------------------------------------ QEMU

def qemu_arg(value):
    """Escape a value for a QEMU option list (commas are doubled)."""
    return str(value).replace(",", ",,")


def recorded_peak(path):
    """The loudest 16-bit sample QEMU has recorded so far (its WAV header is only
    finished at exit, so the samples are read raw, after the 44-byte header)."""
    import array
    try:
        data = open(path, "rb").read()[44:]
    except OSError:
        return 0
    samples = array.array("h", data[:len(data) // 2 * 2])
    return max((abs(s) for s in samples), default=0)


def qemu_command(mode, secret, extra_fw_cfg, ctl_path=None, model=None, console=None, disk=None, log=None, audio=None):
    """mode: 'dev' (direct kernel boot), 'image' (qcow2 under OVMF) or 'iso'.
    `console` is the chardev (without id) for the first serial port, ttyS0:
    the firmware's, AstaBoot's and the kernel's console, and Asta's main
    terminal line, like `qemu -nographic`. `log` is one for a second serial
    port, ttyS1, where init writes its log (and the test runner its output)."""
    for path in (sys.executable, KEYPROXY, EGRESS):
        # QEMU splits guestfwd's command on spaces; we can't quote around that.
        if any(c.isspace() for c in path):
            sys.exit(f"paths with spaces aren't supported for QEMU's guestfwd: {path!r}")
    # Without KVM, emulate a modern CPU: the default model lacks instructions
    # (e.g. AVX2) that prebuilt programs such as Claude Code expect.
    accel = ["-accel", "kvm", "-cpu", "host"] if kvm_usable() else ["-accel", "tcg", "-cpu", "max"]
    proxy_cmd = qemu_arg(f"{sys.executable} {KEYPROXY} --stdio")
    egress_cmd = qemu_arg(f"{sys.executable} {EGRESS} --stdio")
    # restrict=on: the guest reaches nothing by itself, only these two
    # forwarded addresses, each served by a fresh host process per connection.
    nic = (f"user,model=virtio-net-pci,restrict=on,"
           f"guestfwd=tcp:{API_ADDR}:{API_PORT}-cmd:{proxy_cmd},"
           f"guestfwd=tcp:{EGRESS_ADDR}:{EGRESS_PORT}-cmd:{egress_cmd}")
    cmd = ["qemu-system-x86_64", "-machine", "q35", "-m", "2G", "-smp", "2", *accel,
           "-nic", nic, "-display", "none", "-no-reboot"]
    if mode == "dev":
        cmd += ["-kernel", os.path.join(OUT, "bzImage")]
    elif mode == "iso":
        code, vars_template = find_ovmf()
        if code is None:
            sys.exit("no OVMF firmware found (see: asta.py preflight)")
        vars_path = os.path.join(OUT, "asta-iso-vars.fd")
        shutil.copy(vars_template, vars_path)
        # The live CD on virtio-scsi, booted first; `disk` is the (empty) disk to install onto.
        cmd += ["-drive", f"if=pflash,format=raw,readonly=on,file={qemu_arg(code)}",
                "-drive", f"if=pflash,format=raw,file={qemu_arg(vars_path)}",
                "-device", "virtio-scsi-pci,id=scsi",
                "-drive", f"if=none,id=cd,media=cdrom,readonly=on,file={qemu_arg(os.path.join(OUT, 'asta.iso'))}",
                "-device", "scsi-cd,drive=cd,bootindex=0",
                "-drive", f"if=virtio,format=qcow2,file={qemu_arg(disk)}"]
    else:
        code, vars_template = find_ovmf()
        if code is None:
            sys.exit("no OVMF firmware found (see: asta.py preflight)")
        # UEFI variables belong to a disk: a test's throwaway disk gets its own,
        # so one VM's boot entries never reach another with different hardware.
        vars_path = disk + ".vars.fd" if disk else os.path.join(OUT, "asta-vars.fd")
        if not os.path.exists(vars_path):
            shutil.copy(vars_template, vars_path)
        cmd += ["-drive", f"if=pflash,format=raw,readonly=on,file={qemu_arg(code)}",
                "-drive", f"if=pflash,format=raw,file={qemu_arg(vars_path)}",
                "-drive", f"if=virtio,format=qcow2,file={qemu_arg(disk or os.path.join(OUT, 'asta.qcow2'))}"]
    # A display and input: virtio-gpu (KMS in the guest), keyboard and tablet.
    # -vga none: q35 otherwise adds a standard VGA card, which becomes the
    # first screen (showing only the firmware) instead of virtio-gpu.
    cmd += ["-vga", "none", "-device", "virtio-gpu-pci", "-device", "virtio-keyboard-pci", "-device", "virtio-tablet-pci"]
    # Serial ports: ttyS0 is the terminal (init's main line, named in fw_cfg
    # so init doesn't take the screen's tty1 for it); ttyS1 init's log.
    cmd += ["-chardev", f"{console or 'null'},id=ser0", "-serial", "chardev:ser0"]
    extra_fw_cfg = {"console": "ttyS0", **extra_fw_cfg}
    if log:
        cmd += ["-chardev", f"{log},id=ser1", "-serial", "chardev:ser1"]
        extra_fw_cfg["log"] = "ttyS1"
    # Sound: an HD Audio card (as virt-manager adds), its output recorded to
    # the WAV file `audio` (tests listen to it there).
    if audio:
        cmd += ["-audiodev", f"wav,id=snd0,path={qemu_arg(audio)}",
                "-device", "ich9-intel-hda", "-device", "hda-output,audiodev=snd0"]
    if mode == "dev":
        extra_fw_cfg["diskless"] = "1"   # don't wait for disks that won't come
    cmd += ["-device", "virtio-serial-pci"]
    if ctl_path:
        cmd += ["-chardev", f"socket,id=ctl,path={qemu_arg(ctl_path)},server=on,wait=on",
                "-device", "virtserialport,chardev=ctl,name=asta.ctl"]
    fw = {"secret": secret, "egress": f"{EGRESS_ADDR}:{EGRESS_PORT}", **extra_fw_cfg}
    if model:
        fw["model"] = model
    for k, v in fw.items():
        # QEMU splits option values on commas; a literal comma is written ",,".
        cmd += ["-fw_cfg", f"name=opt/asta/{k},string={qemu_arg(v)}"]
    # Test runs only: a sandbox that intercepts TLS can hand its root
    # certificate to the test at runtime (ASTA_TEST_CA). Never in an image.
    test_ca = os.environ.get("ASTA_TEST_CA")
    if test_ca and "test" in extra_fw_cfg and os.path.isfile(test_ca):
        cmd += ["-fw_cfg", f"name=opt/asta/test-ca,file={qemu_arg(test_ca)}"]
    return cmd


def proxy_env(secret):
    env = dict(os.environ)
    env["KEYPROXY_SECRET"] = secret
    return env


FACTORY = os.path.join(OUT, "asta.qcow2")
USER_DISK = os.path.join(OUT, "asta-disk.qcow2")


def load_json(path):
    try:
        with open(path) as f:
            return json.load(f)
    except (OSError, ValueError):
        return None


def partition_opts(disk, layout):
    """qemu-img image options for just the root partition of `disk`."""
    return (f"driver=raw,offset={int(layout['root_offset'])},size={int(layout['root_bytes'])},"
            f"file.driver=qcow2,file.file.filename={qemu_arg(disk)}")


def forget_vars(disk):
    """A new disk starts with fresh UEFI variables."""
    try:
        os.remove(disk + ".vars.fd")
    except FileNotFoundError:
        pass


def prepare_user_disk(fresh=False):
    """Your own disk, out/asta-disk.qcow2: a copy of the freshly built image
    whose root partition (/persist: login, homes, settings) survives rebuilds.
    When the image is newer, the OS parts are replaced and /persist carried over."""
    layout = load_json(os.path.join(OUT, "asta.layout.json"))
    meta_path = USER_DISK + ".json"
    meta = load_json(meta_path)
    factory_time = os.path.getmtime(FACTORY)
    if fresh and os.path.exists(USER_DISK):
        os.replace(USER_DISK, USER_DISK + ".old")
        forget_vars(USER_DISK)
        print(f"Starting over: your old disk is now {USER_DISK}.old", file=sys.stderr)
    if not os.path.exists(USER_DISK):
        shutil.copyfile(FACTORY, USER_DISK)
    elif meta is None:
        # A disk without its record: never overwrite it (it may hold a login
        # and work). Boot it as it is; the next rebuild can update it.
        print("Booting your existing disk as it is (its record out/asta-disk.qcow2.json is missing).",
              file=sys.stderr)
        factory_time = layout = None   # unknown: a later update will refuse rather than guess
    elif meta.get("factory_time") != factory_time:
        if layout is None or meta.get("layout") != layout:
            print("The new image has a different partition layout, so your disk can't be updated in place.\n"
                  "Booting your existing disk. Start over with: host/run.sh --fresh", file=sys.stderr)
            return USER_DISK
        print("Updating your disk to the newly built image, keeping /persist...", file=sys.stderr)
        new = USER_DISK + ".new"
        shutil.copyfile(FACTORY, new)
        subprocess.run(["qemu-img", "convert", "-n", "--image-opts", partition_opts(USER_DISK, layout),
                        "--target-image-opts", partition_opts(new, layout)], check=True)
        os.replace(USER_DISK, USER_DISK + ".old")
        os.replace(new, USER_DISK)
        forget_vars(USER_DISK)
        print(f"Done (the previous disk is kept as {USER_DISK}.old).", file=sys.stderr)
    tmp = meta_path + ".new"
    with open(tmp, "w") as f:
        json.dump({"factory_time": factory_time, "layout": layout}, f)
        f.flush()
        os.fsync(f.fileno())
    os.replace(tmp, meta_path)
    return USER_DISK


def empty_disk(path, size="16G"):
    subprocess.run(["qemu-img", "create", "-q", "-f", "qcow2", path, size], check=True)


def run_pc(args):
    """Boot like a plain PC, as on real hardware or a hand-made VM: a SATA disk
    (your own copy, as run.sh uses), standard VGA, PS/2 keyboard and mouse,
    an Intel e1000e NIC on QEMU's ordinary NAT (no egress proxy: it reaches
    the internet directly, and your host), no virtio, no fw_cfg hints. So
    the screen is the main console, the serial port waits for Enter, and
    with no keyproxy the agents ask for an OpenRouter key."""
    if not os.path.exists(FACTORY):
        sys.exit("nothing to boot yet: run host/build.sh first")
    disk = prepare_user_disk(args.fresh)
    code, vars_template = find_ovmf()
    if code is None:
        sys.exit("no OVMF firmware found (see: asta.py preflight)")
    vars_path = os.path.join(OUT, "asta-pc-vars.fd")
    if not os.path.exists(vars_path):
        shutil.copy(vars_template, vars_path)
    accel = ["-accel", "kvm", "-cpu", "host"] if kvm_usable() else ["-accel", "tcg", "-cpu", "max"]
    cmd = ["qemu-system-x86_64", "-machine", "q35", "-m", "4G", "-smp", "2", *accel, "-no-reboot",
           "-drive", f"if=pflash,format=raw,readonly=on,file={qemu_arg(code)}",
           "-drive", f"if=pflash,format=raw,file={qemu_arg(vars_path)}",
           "-device", "ahci,id=ahci",
           "-drive", f"if=none,id=disk,format=qcow2,file={qemu_arg(disk)}",
           "-device", "ide-hd,drive=disk,bus=ahci.0",
           "-vga", "std", "-nic", "user,model=e1000e",
           "-serial", "mon:stdio"]
    if args.vnc:
        cmd += ["-display", "vnc=127.0.0.1:0"]
        print("The screen is on VNC at 127.0.0.1:5900 (this machine only).", file=sys.stderr)
    elif not (os.environ.get("DISPLAY") or os.environ.get("WAYLAND_DISPLAY")):
        sys.exit("--pc needs a screen: run it on a desktop, or add --vnc")
    print("Booting Asta as a plain PC: the agent starts on the screen; this terminal is the\n"
          "serial port (press Enter for a session). Ctrl-A X quits.", file=sys.stderr)
    return subprocess.call(cmd)


LIBVIRT_XML = os.path.join(ROOT, "host", "asta-libvirt.xml")
LIBVIRT_IMAGES = "/var/lib/libvirt/images"


def libvirt_xml(name, disk, iso=None):
    """host/asta-libvirt.xml with this VM's name and files (and the ISO's
    CD-ROM, after the disk in the boot order: the empty disk can't boot, so
    the ISO does; once Asta is installed, the disk does)."""
    with open(LIBVIRT_XML) as f:
        xml = f.read()
    xml = xml[xml.index("<domain"):]
    for old, new in [("<name>asta</name>", f"<name>{name}</name>"),
                     ("/var/lib/libvirt/images/asta.qcow2", disk)]:
        if old not in xml:
            sys.exit(f"host/asta-libvirt.xml has no {old!r}: update make-vm along with it")
        xml = xml.replace(old, new)
    if iso:
        start = xml.index("<!-- The live ISO")
        end = xml.index("-->", xml.index("</disk>", start)) + 3
        block = xml[start:end]
        cdrom = block[block.index("<disk"):block.rindex("</disk>") + len("</disk>")]
        xml = xml[:start] + cdrom.replace("/var/lib/libvirt/images/asta.iso", iso) + xml[end:]
    return xml


def make_vm(args):
    """Make a libvirt VM for virt-manager: copy the built disk (or the ISO and
    an empty disk) into libvirt's images and define the VM from
    host/asta-libvirt.xml. Start it from virt-manager like any other VM."""
    name = args.name
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,40}", name):
        sys.exit(f"bad VM name {name!r}")
    if not os.path.exists("/dev/kvm"):
        sys.exit("no KVM on this machine (/dev/kvm): libvirt can't run the VM (enable virtualization in the BIOS/UEFI setup)")
    if not shutil.which("virsh"):
        sys.exit("virsh isn't installed (it comes with virt-manager: libvirt-clients on Debian/Ubuntu, libvirt-client on Fedora)")
    sudo = [] if os.geteuid() == 0 else ["sudo"]
    virsh = sudo + ["virsh", "-c", "qemu:///system"]
    src = os.path.join(OUT, "asta.iso" if args.iso else "asta.qcow2")
    if not os.path.exists(src):
        sys.exit(f"no {os.path.relpath(src, ROOT)} yet: run {'host/build-iso.sh' if args.iso else 'host/build.sh'}")
    if subprocess.run(virsh + ["dominfo", name], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).returncode == 0:
        sys.exit(f"a VM called {name} already exists. Pick another name (--name), or remove it first:\n"
                 f"  sudo virsh -c qemu:///system undefine --nvram {name}")
    disk = os.path.join(LIBVIRT_IMAGES, f"{name}.qcow2")
    iso = os.path.join(LIBVIRT_IMAGES, f"{name}.iso") if args.iso else None
    for path in filter(None, [disk, iso]):
        if os.path.exists(path):
            sys.exit(f"{path} already exists; not overwriting it (it may hold your work). Remove it, or pick another --name.")
    def run_cmd(cmd):
        print("+ " + " ".join(cmd), file=sys.stderr)
        subprocess.run(cmd, check=True)
    if args.iso:
        run_cmd(sudo + ["cp", src, iso])
        run_cmd(sudo + ["qemu-img", "create", "-q", "-f", "qcow2", disk, f"{args.disk_gb}G"])
    else:
        run_cmd(sudo + ["cp", src, disk])
    xml = libvirt_xml(name, disk, iso)
    with tempfile.NamedTemporaryFile("w", suffix=".xml", delete=False) as f:
        f.write(xml)
        xml_path = f.name
    try:
        os.chmod(xml_path, 0o644)
        run_cmd(virsh + ["define", xml_path])
    finally:
        os.remove(xml_path)
    net = subprocess.run(virsh + ["net-info", "default"], capture_output=True, text=True)
    if net.returncode != 0 or not re.search(r"Active:\s+yes", net.stdout):
        print("\nlibvirt's default network isn't running; start it (and at every boot) with:\n"
              "  sudo virsh -c qemu:///system net-start default\n"
              "  sudo virsh -c qemu:///system net-autostart default", file=sys.stderr)
    what = "the live ISO (then: asta install /dev/vda)" if args.iso else "Asta"
    print(f"\nMade the VM {name!r}: open virt-manager and start it. It boots {what};\n"
          f"the coding agent starts on its screen. (Or: virsh -c qemu:///system start {name})", file=sys.stderr)
    return 0


def run(args):
    if args.pc:
        return run_pc(args)
    if args.iso:
        if not os.path.exists(os.path.join(OUT, "asta.iso")):
            sys.exit("no out/asta.iso yet: run host/build-iso.sh")
        target = os.path.join(OUT, "asta-install.qcow2")
        if not os.path.exists(target):
            empty_disk(target)
            print(f"Made an empty 16 GB disk to install onto: {target}", file=sys.stderr)
        secret = secrets.token_hex(16)
        cmd = qemu_command("iso", secret, {}, model=args.model, console="stdio,mux=on,signal=off", disk=target,
                           log=f"file,path={qemu_arg(os.path.join(OUT, 'serial.log'))}")
        cmd += ["-monitor", f"unix:{qemu_arg(os.path.join(OUT, 'monitor.sock'))},server=on,wait=off"]
        if args.vnc:
            cmd += ["-display", "vnc=127.0.0.1:0"]
        elif os.environ.get("DISPLAY") or os.environ.get("WAYLAND_DISPLAY"):
            cmd += ["-display", "default"]
        print("Booting the live ISO. Ask Claude to install, or run: asta install /dev/vda --yes", file=sys.stderr)
        return subprocess.call(cmd, env=proxy_env(secret))
    if not os.path.exists(os.path.join(OUT, "bzImage") if args.dev else FACTORY):
        sys.exit("nothing to boot yet: run host/build.sh first")
    disk = None if args.dev else prepare_user_disk(args.fresh)
    secret = secrets.token_hex(16)
    # Your terminal is the serial console (ttyS0), as with `qemu -nographic`:
    # the firmware, AstaBoot, the kernel's messages, then Asta's main console,
    # where the coding agent starts. init's log goes to out/serial.log (ttyS1).
    # Ctrl-A X quits QEMU. QEMU's monitor is on a socket (out/monitor.sock),
    # not your terminal: nothing the guest prints can reach it.
    serial_log = f"file,path={qemu_arg(os.path.join(OUT, 'serial.log'))}"
    if args.dev:
        # No seed, so no coding agent: the native agent runs on the terminal.
        cmd = qemu_command("dev", secret, {}, model=args.model, console="stdio,mux=on,signal=off", log=serial_log)
        cmd += ["-monitor", f"unix:{qemu_arg(os.path.join(OUT, 'monitor.sock'))},server=on,wait=off"]
        print("Booting Asta (--dev: native agent only). Quit QEMU with Ctrl-A then X.", file=sys.stderr)
    else:
        cmd = qemu_command("image", secret, {}, model=args.model, console="stdio,mux=on,signal=off", disk=disk, log=serial_log)
        cmd += ["-monitor", f"unix:{qemu_arg(os.path.join(OUT, 'monitor.sock'))},server=on,wait=off"]
        # The screen: a window when you have a desktop, VNC on localhost if asked.
        if args.vnc:
            cmd += ["-display", "vnc=127.0.0.1:0"]
            print("The screen is on VNC at 127.0.0.1:5900 (this machine only).", file=sys.stderr)
        elif os.environ.get("DISPLAY") or os.environ.get("WAYLAND_DISPLAY"):
            cmd += ["-display", "default"]
        else:
            print("No desktop here, so the VM's screen isn't shown (add --vnc to see it).", file=sys.stderr)
        print("Booting Asta (init's log: out/serial.log). Quit QEMU with Ctrl-A then X.", file=sys.stderr)
    return subprocess.call(cmd, env=proxy_env(secret))


# ------------------------------------------------------------------ the test

def normalise(s):
    return " ".join(s.split())


class Grader:
    def __init__(self, run_code, expect_root=None, console=None):
        self.run_code = run_code
        self.proc_version = None
        self.results = {}
        self.expect_root = expect_root
        self.console = console
        self.monitor = None

    def grade(self, fact):
        if fact.get("run") != self.run_code:
            raise RuntimeError(f"fact with the wrong run code: {fact!r}")
        check = fact.get("check")
        reply = fact.get("reply") or ""
        if fact.get("error"):
            return False, f"agent error: {fact['error']}"
        if check == "read":
            ok = bool(self.proc_version) and normalise(self.proc_version) in normalise(reply)
            return ok, "reply contains the /proc/version line" if ok else "reply lacks the exact /proc/version line"
        if check == "write":
            content = fact.get("file")
            ok = content in ("hello from ergo", "hello from ergo\n")
            return ok, "file content is exact" if ok else f"file content was {content!r}"
        if check == "seed":
            out = fact.get("output") or ""
            failed = [l for l in out.splitlines() if l.startswith("FAIL ")]
            passed = [l for l in out.splitlines() if l.startswith("ok ")]
            ok = fact.get("exit_code") == 0 and not failed and len(passed) >= SEED_CHECKS
            if ok:
                return True, f"{len(passed)} seed checks passed inside the VM"
            return False, "; ".join(failed) or f"exit {fact.get('exit_code')}, {len(passed)} checks passed"
        if check == "count":
            expected = fact.get("entries")
            numbers = [int(n) for n in re.findall(r"\b\d+\b", reply)]
            ok = expected is not None and expected in numbers
            return ok, f"reply has the count {expected}" if ok else f"expected {expected}, reply numbers {numbers}"
        if check == "graphics":
            return self.grade_graphics(fact)
        if check in ("term", "calc", "term-claude", "doom"):
            return self.grade_app(check, fact)
        if check == "doom-result":
            # Enter through the menus has started a game: let it play a moment.
            time.sleep(20)
            screendump(self.monitor, os.path.join(OUT, "test-doom-result.png"))
            frames = [int(n) for n in re.findall(r"frames=(\d+)", fact.get("text") or "")]
            ok = bool(frames) and max(frames) > 0
            # The menus' Enter presses make sounds: they must have reached the card.
            peak = recorded_peak(os.path.join(OUT, "test-audio.wav"))
            if not ok:
                return False, f"app text: {fact.get('text')!r}"
            if peak < 1000:
                return False, f"Doom runs, but no sound reached the sound card (peak {peak} in out/test-audio.wav)"
            return True, f"Doom is running, with sound (peak {peak}; out/test-doom.png, out/test-doom-result.png)"
        if check in ("term-result", "calc-result"):
            want = {"term-result": r"^typed-ok$", "calc-result": r"display=42"}[check]
            ok = bool(re.search(want, fact.get("text") or "", re.M))
            screendump(self.monitor, os.path.join(OUT, f"test-{check}.png"))
            return ok, "the app shows what was typed" if ok else f"app text: {(fact.get('text') or '')[-300:]!r}"
        if check == "install":
            return grade_steps(fact.get("steps") or {}, INSTALL_EXPECT)
        if check == "installed":
            return grade_steps(fact.get("steps") or {}, INSTALLED_EXPECT)
        if check == "rescue":
            return grade_steps(fact.get("steps") or {}, RESCUE_EXPECT)
        if check == "world":
            return grade_steps(fact.get("steps") or {}, WORLD_EXPECT)
        if check == "pkg":
            return grade_steps(fact.get("steps") or {}, PKG_EXPECT)
        if check == "bootprep":
            return grade_steps(fact.get("steps") or {}, BOOTPREP_EXPECT)
        if check == "booted":
            return grade_steps(fact.get("steps") or {}, BOOTED_EXPECT)
        if check == "selfedit":
            return grade_steps(fact.get("steps") or {}, SELFEDIT_EXPECT)
        if check == "network":
            return grade_steps(fact.get("steps") or {}, NETWORK_EXPECT)
        if check == "wifi":
            return grade_steps(fact.get("steps") or {}, WIFI_EXPECT)
        if check == "egress":
            return grade_egress(fact.get("answers") or {})
        if check == "console":
            return self.grade_console(fact)
        return False, f"unknown check {check!r}"

    def grade_graphics(self, fact):
        if fact.get("error"):
            return False, fact["error"]
        if not str(fact.get("gui_before", "")).startswith("off"):
            return False, f"the GUI was running before it was asked for: {fact.get('gui_before')!r}"
        if fact.get("hello") != "shown":
            return False, f"asta-hello said {fact.get('hello')!r}"
        windows = [l.split("\t") for l in (fact.get("windows") or "").splitlines()]
        win = next((w for w in windows if w and w[0] == "Hello from Asta"), None)
        if not win or len(win) != 5:
            return False, f"no 'Hello from Asta' window in {fact.get('windows')!r} ({fact.get('windows_error') or 'read fine'})"
        x, y, w, h = (int(v) for v in win[1:])
        if (w, h) != (400, 300):
            return False, f"window is {w}x{h}, expected 400x300"
        shot = screendump(self.monitor, os.path.join(OUT, "test-screen.png"))
        if shot is None:
            return False, "no screenshot from QEMU"
        sw, sh, pixel = shot
        expect = {
            "orange left half": ((x + 50, y + 50), (0xe6, 0x7e, 0x22)),
            "green right half": ((x + 350, y + 50), (0x27, 0xae, 0x60)),
            "white square": ((x + 200, y + 150), (0xff, 0xff, 0xff)),
            "focused title bar": ((x + 60, y - 13), (0x3b, 0x6e, 0xa5)),
            "desktop": ((sw - 5, 5), (0x1b, 0x26, 0x38)),
        }
        wrong = []
        for what, ((px, py), want) in expect.items():
            got = pixel(px, py)
            if got is None or any(abs(a - b) > 12 for a, b in zip(got, want)):
                wrong.append(f"{what} at ({px},{py}) is {got}, expected {want}")
        if wrong:
            return False, "; ".join(wrong) + " (see out/test-screen.png)"
        return True, f"window drawn at ({x},{y}) on a {sw}x{sh} screen, pixels right (out/test-screen.png)"

    def grade_app(self, check, fact):
        """An app is up; check it, save a screenshot, then type into it."""
        if fact.get("error"):
            return False, fact["error"]
        text = fact.get("text") or ""
        want = {"term": "bash-", "calc": "display=0", "term-claude": "Claude Code", "doom": "frames="}[check]
        if want not in text:
            return False, f"{check} shows {text[-300:]!r}"
        time.sleep(3)   # let the compositor catch up (software emulation is slow)
        screendump(self.monitor, os.path.join(OUT, f"test-{check}.png"))
        keys = {"term": "e c h o spc t y p e d minus o k ret", "calc": "1 2 shift-equal 3 0 equal"}.get(check)
        if keys:
            hmp(self.monitor, [f"sendkey {k}" for k in keys.split()])
        if check == "doom":
            # Title screen -> menu -> New Game -> episode -> skill: Enter, slowly.
            for _ in range(5):
                time.sleep(3)
                hmp(self.monitor, ["sendkey ret"])
        return True, f"{check} running (out/test-{check}.png)"

    def grade_console(self, fact):
        problems = []
        uid = "0" if self.expect_root else "1000"
        if fact.get("uids") != " ".join([uid] * 4):
            problems.append(f"Claude Code runs with uids {fact.get('uids')!r}, expected all {uid}")
        if fact.get("tty_nr") != str(TTYS0_TTY_NR):
            problems.append(f"its terminal is {fact.get('tty_nr')!r}, not ttyS0 ({TTYS0_TTY_NR})")
        if not fact.get("pid") or fact.get("session") != fact.get("pid"):
            problems.append("it doesn't lead its own session (no job control)")
        if fact.get("https_proxy") != f"http://{EGRESS_ADDR}:{EGRESS_PORT}":
            problems.append(f"HTTPS_PROXY is {fact.get('https_proxy')!r}")
        want = f"claude-root = {'yes' if self.expect_root else 'no'}\nagent = claude-code\ntimezone = {TEST_TIMEZONE}\n"
        if not (fact.get("settings") or "").endswith(want):
            problems.append(f"settings file is {fact.get('settings')!r}")
        try:
            lo_up = int(fact.get("loopback_flags") or "0", 16) & 1
        except ValueError:
            lo_up = 0
        if not lo_up:
            problems.append(f"loopback isn't up (flags {fact.get('loopback_flags')!r})")
        if fact.get("localtime") != f"/usr/share/zoneinfo/{TEST_TIMEZONE}":
            problems.append(f"/etc/localtime -> {fact.get('localtime')!r}")
        # Claude Code draws with cursor moves between words, so compare the
        # screen with its escape sequences turned into spaces.
        welcome = re.compile(r"Saved\..*Welcome\s+to\s+Claude\s+Code", re.S)
        waited = time.monotonic()
        while not welcome.search(plain_text(self.console.text() if self.console else "")):
            if time.monotonic() - waited > 300:
                problems.append("Claude Code's welcome screen never appeared on ttyS0 after the questions")
                break
            time.sleep(2)
        if problems:
            return False, "; ".join(problems)
        return True, f"Claude Code on ttyS0 as uid {uid}, own session, proxy and settings right"


class Console:
    """The test's end of the serial console (ttyS0): records everything the VM
    shows there (firmware, AstaBoot, kernel, the console session), answers
    terminal queries like a 120x40 terminal would, and can type into it."""
    ROWS, COLS = 40, 120

    def __init__(self, path, log_path, qemu, answers=(), also=None):
        self.path, self.qemu = path, qemu
        self.also = also   # the run's shared log, which key hygiene scans
        # [(text to wait for, what to type)], answered in order.
        self.answers = list(answers)
        self.answered_at = 0
        self.log = open(log_path, "wb")
        self.sock = None
        self.seen = b""
        self.lock = threading.Lock()
        threading.Thread(target=self._run, daemon=True).start()

    def _run(self):
        while self.sock is None and self.qemu.poll() is None:
            try:
                s = socket.socket(socket.AF_UNIX)
                s.connect(self.path)
                self.sock = s
            except OSError:
                time.sleep(0.2)
        if self.sock is None:
            return
        while True:
            try:
                data = self.sock.recv(65536)
            except OSError:
                return
            if not data:
                return
            self.log.write(data)
            self.log.flush()
            if self.also is not None:
                try:
                    self.also.write(data)
                    self.also.flush()
                except (OSError, ValueError):
                    pass
            with self.lock:
                self.seen = (self.seen + data)[-MAX_FACT_BYTES:]
            text = self.text()
            while self.answers and self.answers[0][0] in text[self.answered_at:]:
                prompt, reply = self.answers.pop(0)
                self.answered_at = text.index(prompt, self.answered_at) + len(prompt)
                self.type(reply)
            # Answer what a real terminal would: window size and cursor position.
            if b"\x1b[18t" in data:
                self.type(f"\x1b[8;{self.ROWS};{self.COLS}t")
            if b"\x1b[6n" in data:
                self.type(f"\x1b[{self.ROWS};{self.COLS}R")

    def type(self, text):
        if self.sock is not None:
            try:
                self.sock.sendall(text.encode())
            except OSError:
                pass

    def text(self):
        with self.lock:
            return self.seen.decode(errors="replace")

    def close(self):
        if self.sock is not None:
            self.sock.close()
        self.log.close()


def hmp(monitor, commands):
    """Send QEMU monitor commands (e.g. sendkey) one by one."""
    try:
        s = socket.socket(socket.AF_UNIX)
        s.settimeout(10)
        s.connect(monitor)
        s.recv(4096)
        for c in commands:
            s.sendall((c + "\n").encode())
            time.sleep(0.15)
        s.close()
    except OSError as e:
        print(f"\n--- monitor command failed: {e}")


def screendump(monitor, png_path):
    """Ask QEMU for the screen, save it as PNG, and return (w, h, pixel(x, y))."""
    import zlib
    ppm = png_path + ".ppm"
    try:
        os.remove(ppm)
    except OSError:
        pass
    try:
        s = socket.socket(socket.AF_UNIX)
        s.settimeout(10)
        s.connect(monitor)
        s.recv(4096)
        s.sendall(f"screendump {ppm}\n".encode())
        deadline = time.monotonic() + 30
        last = -1
        while time.monotonic() < deadline:
            time.sleep(0.5)
            size = os.path.getsize(ppm) if os.path.exists(ppm) else -1
            if size > 0 and size == last:
                break
            last = size
        s.close()
        data = open(ppm, "rb").read()
    except OSError as e:
        print(f"\n--- screendump failed: {e}")
        return None
    # P6 header: magic, width, height, maxval, each followed by whitespace.
    parts = data.split(maxsplit=4)
    if len(parts) < 5 or parts[0] != b"P6":
        return None
    w, h = int(parts[1]), int(parts[2])
    pixels = parts[4][: w * h * 3]
    rows = b"".join(b"\x00" + pixels[y * w * 3:(y + 1) * w * 3] for y in range(h))
    def chunk(kind, body):
        c = kind + body
        return len(body).to_bytes(4, "big") + c + zlib.crc32(c).to_bytes(4, "big")
    png = b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", w.to_bytes(4, "big") + h.to_bytes(4, "big") + bytes([8, 2, 0, 0, 0])) + \
        chunk(b"IDAT", zlib.compress(rows, 6)) + chunk(b"IEND", b"")
    with open(png_path, "wb") as f:
        f.write(png)
    os.remove(ppm)

    def pixel(x, y):
        if not (0 <= x < w and 0 <= y < h):
            return None
        i = (y * w + x) * 3
        return tuple(pixels[i:i + 3])
    return w, h, pixel


ANSI = re.compile(r"\x1b(\[[0-9;?<>=]*[ -/]*[@-~]|\][^\x07\x1b]*(\x07|\x1b\\)|[()][0-9A-Za-z]|[0-9A-Za-z=>])")


def plain_text(screen):
    """Terminal output with escape sequences replaced by spaces."""
    return ANSI.sub(" ", screen)


# asta-cli, step by step: (step, must match, must not match).
NETWORK_EXPECT = [
    ("boot_brief", r"eth0\s+10\.0\.2\.15/24\s+dhcp\s+up\s+up", None),
    # QEMU's DHCP sends no router with restrict=on: only the connected route.
    ("boot_route", r"C\s+10\.0\.2\.0/24 is directly connected, eth0", None),
    ("static", r"Confirmed, and saved", r"Check failed"),
    ("static_brief", r"eth0\s+10\.0\.2\.50/24\s+static\s+up\s+up", None),
    ("health_static", r"^200 ok", None),
    ("bad_gateway", r"Check failed: the gateway 10\.0\.2\.77 doesn't answer.*Restored the previous settings", None),
    ("after_revert_route", r"Codes:", r"10\.0\.2\.77"),
    ("back_to_dhcp", r"Confirmed, and saved", r"Check failed"),
    ("final_brief", r"eth0\s+10\.0\.2\.15/24\s+dhcp\s+up\s+up", None),
    ("startup", r"interface eth0\n ip address dhcp", r"10\.0\.2\.77"),
    ("help", r"running-config.*startup-config", None),
    ("ambiguous", r"% Ambiguous command", None),
    ("health_final", r"^200 ok", None),
]
INSTALL_EXPECT = [
    ("live", r"live", None),
    ("mounts", r" /usr squashfs ", None),
    ("mounts", r"overlay /persist overlay", None),
    ("plan", r"Nothing written", None),
    ("refuse_partition", r"doesn't look like a whole disk", None),
    ("install", r"Installed\.", r"failed"),
]
INSTALLED_EXPECT = [
    ("mounts", r"/dev/vda3 /persist ext4", None),
    ("mounts", r"/dev/vda2 /usr squashfs", None),
    ("gen", r"current: 1\nrelease: 1", None),
    ("probe", r"asta-probe 1", None),
]
WORLD_EXPECT = [
    ("create", r"verified; unpacking", None),
    ("create", r"world alp ready", None),
    ("release", r"^3\.25\.0", None),
    ("hostname", r"^alp$", None),
    ("sandbox", r"^pid=1$", None),
    ("sandbox", r"^secret=hidden$", None),
    ("sandbox", r"^disk=hidden$", None),
    ("sandbox", r"^input=hidden$", None),
    ("sandbox", r"^ifaces=lo,$", None),
    ("sandbox", r"^CapBnd:\s+00000000a00005fb$", None),
    ("sandbox", r"^procs=[1-6]$", None),
    ("sandbox", r"^mknod=refused$", None),
    ("sandbox", r"^chroot=refused$", None),
    ("sandbox", r"^mount=refused$", None),
    ("sandbox", r"^chmod=refused$", None),
    ("sandbox", r"^sysctl=refused$", None),
    ("apk", r"OK:", None),
    ("wayland_info", r"wl_compositor", None),
    ("wayland_info", r"xdg_wm_base", None),
    ("list", r"alp\s+alpine 3\.25\.0", None),
]
PKG_EXPECT = [
    ("setup", r"^Ok\(\(\)\)$", None),
    ("evil_build", r"build\.rs\"? isn't allowed", r"installed as"),
    ("evil_check", r"the generator changed \"system\.spec\"", r"installed as"),
    ("install", r"capabilities", None),
    ("install", r"VERDICT: APPROVE", None),
    ("install", r"greet installed as /current/bin/greet \(runs as pkgapp", None),
    ("run", r"^hello, Asta \(from a prompt package; home /persist/pkg/home\)$", None),
    ("link", r"^/asta/asta-pkg$", None),
    ("list", r"^greet\s+-$", None),
]
BOOTPREP_EXPECT = [
    ("boot_list", r"^1\tconfirmed\tthe factory image$", None),
    ("boot_list", r"^2\tconfirmed\t", None),
    ("boot_list", r"^current\t2$", None),
]
BOOTED_EXPECT = [
    # AstaBoot handed the words to Linux; the boot chat chose generation 1.
    ("cmdline", r"(^|\s)asta\.chat=706c6561736520626f6f742074686520666163746f727920696d616765(\s|$)", None),
    ("current", r"generations/1$", None),
    ("boot_list", r"^current\t1$", None),
]
RESCUE_EXPECT = [
    ("setup", r"broken generation 2 is the release", None),
    ("before", r"exit=1", None),
    ("transcript", r"\bgen\b", None),
    ("log", r"^\s*[3-9]\*\s+confirmed", None),
    ("after", r"exit=0", None),
]
SELFEDIT_EXPECT = [
    ("status0", r"current: 1\nrelease: 1", None),
    ("probe_v1", r"asta-probe 1", None),
    ("svc0", r"probe\s+running", None),
    ("build2", r"generation 2 built", None),
    ("log2", r"^\s*2\*\s+confirmed", None),
    ("probe_v2", r"asta-probe 2", None),
    ("build3", r"generation 3 built", None),
    ("log3", r"^\s*3\s+failed.*\n\s+failed: gen check failed", None),
    ("log3", r"^\s*2\*\s+confirmed", None),
    ("probe_after_bad", r"asta-probe 2", None),
    ("branches", r"failed/gen-3", None),
    ("src_after", r'VERSION: &str = "2";[\s\S]*GOOD: bool = true;', None),
    ("rollback", r"generation 4 is live on probation", None),
    ("log4", r"^\s*4\*\s+confirmed", None),
    ("probe_final", r"asta-probe 1", None),
    ("svc_final", r"probe\s+running", None),
]
WIFI_EXPECT = [
    ("radios", r"created 2 radios", None),
    ("scan", r"AstaTest\s+-?\d+ dBm\s+WPA2", None),
    ("join", r"Confirmed, and saved", r"Check failed"),
    ("status", r"wpa_state=COMPLETED", None),
    ("status", r"key_mgmt=WPA2-PSK", None),
    ("running", r"ssid AstaTest\n password \*\*\*\*", r"correct-horse"),
    ("password_in", r"^$", None),
    ("secrets_mode", r"^600$", None),
]


def grade_steps(steps, expect):
    """Each step's raw output against what it must (and must not) show."""
    wrong = []
    for step, must, must_not in expect:
        out = str(steps.get(step, ""))
        if must and not re.search(must, out, re.S | re.M):
            wrong.append(f"{step}: expected /{must}/, got {out.strip()[-300:]!r}")
        if must_not and re.search(must_not, out, re.S | re.M):
            wrong.append(f"{step}: must not show /{must_not}/")
    if wrong:
        return False, "; ".join(wrong)
    return True, f"{len(expect)} steps as expected"


def grade_egress(answers):
    """The egress proxy must open a tunnel to a public HTTPS site and refuse the
    rest. Graded at the CONNECT level: this checks the proxy, not the site."""
    expected = {"api.anthropic.com:443": "200", "10.0.2.2:443": "403", "192.168.1.1:443": "403", "1.1.1.1:80": "403"}
    wrong = []
    for target, code in expected.items():
        line = str(answers.get(target, ""))
        parts = line.split()
        if len(parts) < 2 or parts[1] != code:
            wrong.append(f"{target}: {line!r} (wanted {code})")
    if wrong:
        return False, "; ".join(wrong)
    return True, "tunnel to api.anthropic.com opened; host, LAN and port 80 refused"


def test_boot(mode, checks, model, timeout, log_path, claude_root=None, disk=None, snapshot=True, boot_says=None):
    """Boot once and grade the given checks. Returns {check: (passed, why)}.
    `claude_root` (True/False) answers the console's first-boot question.
    `boot_says` is typed at AstaBoot's prompt on the serial console."""
    run_code = secrets.token_hex(8)
    secret = secrets.token_hex(16)
    tmp = tempfile.mkdtemp(prefix="asta-test-")
    ctl_path = os.path.join(tmp, "ctl.sock")
    fw = {"test": "1", "run": run_code, "checks": ",".join(checks)}
    con_path = os.path.join(tmp, "ttyS0.sock")
    mon_path = os.path.join(tmp, "monitor.sock")
    # ttyS0 (firmware, AstaBoot, kernel, console session) on a socket the
    # Console drives; ttyS1 (init's log, the test runner's output) on stdout.
    # wait=on: the VM starts once the Console is connected, so nothing is lost.
    # The image boots with a sound card, recorded to out/test-audio.wav (the Doom check listens).
    audio = os.path.join(OUT, "test-audio.wav") if mode == "image" else None
    cmd = qemu_command(mode, secret, fw, ctl_path=ctl_path, model=model,
                       console=f"socket,path={qemu_arg(con_path)},server=on,wait=on", disk=disk, log="stdio", audio=audio)
    # -snapshot: the test's writes go to a temporary overlay, never to the image.
    cmd += ["-monitor", f"unix:{qemu_arg(mon_path)},server=on,wait=off"]
    if snapshot:
        cmd += ["-snapshot"]
    print(f"\n=== {mode} boot: checks {', '.join(checks)} ({'KVM' if kvm_usable() else 'software emulation'})")
    log = open(log_path, "ab")
    qemu = subprocess.Popen(cmd, env=proxy_env(secret), stdin=subprocess.DEVNULL,
                            stdout=subprocess.PIPE, stderr=subprocess.STDOUT)

    def pump():
        for chunk in iter(lambda: qemu.stdout.read1(4096), b""):
            log.write(chunk)
            log.flush()
            sys.stdout.buffer.write(chunk)
            sys.stdout.flush()

    threading.Thread(target=pump, daemon=True).start()
    answers = []
    if claude_root is not None:
        answers = [("Coding agent [1]: ", "1\r"),    # Claude Code, downloaded now
                   ("Run it as root? [Y/n] ", "y\r" if claude_root else "n\r"),
                   ("Time zone, e.g.", TEST_TIMEZONE + "\r")]
    suffix = "" if claude_root is None else ("-root" if claude_root else "-user")
    console = Console(con_path, os.path.join(OUT, f"test-ttyS0-{mode}{suffix}.log"), qemu, answers, also=log)

    def type_at_boot():
        # At AstaBoot's countdown: a key to stop it, then the request, a key at a time.
        waited = time.monotonic()
        while "press a key" not in console.text():
            if qemu.poll() is not None or time.monotonic() - waited > 300:
                return
            time.sleep(0.2)
        time.sleep(1)
        console.type(" ")
        time.sleep(2)
        for ch in boot_says + "\r":
            console.type(ch)
            time.sleep(0.05)

    if boot_says:
        threading.Thread(target=type_at_boot, daemon=True).start()

    grader = Grader(run_code, expect_root=claude_root, console=console)
    grader.monitor = mon_path
    deadline = time.monotonic() + timeout
    sock = None
    while sock is None:
        if qemu.poll() is not None:
            return {c: (False, "QEMU exited before the control channel opened") for c in checks}
        try:
            sock = socket.socket(socket.AF_UNIX)
            sock.connect(ctl_path)
        except OSError:
            sock = None
            time.sleep(0.2)
            if time.monotonic() > deadline:
                qemu.kill()
                return {c: (False, "timed out") for c in checks}
    sock.settimeout(5)
    buf = b""
    results = {}
    done = False
    try:
        while not done and time.monotonic() < deadline:
            try:
                data = sock.recv(65536)
            except socket.timeout:
                if qemu.poll() is not None:
                    break
                continue
            if not data:
                break
            buf += data
            if len(buf) > MAX_FACT_BYTES and b"\n" not in buf:
                print("\n--- the VM sent an oversized line on the control channel; stopping")
                break
            while b"\n" in buf:
                line, buf = buf.split(b"\n", 1)
                if not line.strip():
                    continue
                try:
                    fact = json.loads(line)
                except ValueError:
                    print("\n--- unreadable line on the control channel; ignored")
                    continue
                if not isinstance(fact, dict) or fact.get("run") != run_code:
                    print("\n--- control message without this run's code; ignored")
                    continue
                if not isinstance(fact.get("check", ""), str):
                    continue
                kind = fact.get("type")
                if kind == "hello":
                    grader.proc_version = fact.get("proc_version")
                    print(f"\n--- VM reports: {grader.proc_version}")
                elif kind == "fact":
                    ok, why = grader.grade(fact)
                    attempt = fact.get("attempt", 1)
                    retryable = fact.get("check") in ("read", "write", "count")   # only model checks vary
                    verdict = "pass" if ok else ("retry" if retryable and attempt < 2 else "fail")
                    print(f"\n--- {fact['check']} attempt {attempt}: {verdict.upper()} ({why})")
                    if verdict != "retry":
                        results[fact["check"]] = (ok, why)
                    sock.sendall((json.dumps({"verdict": verdict}) + "\n").encode())
                elif kind == "done":
                    done = True
    finally:
        try:
            qemu.wait(timeout=60)
        except subprocess.TimeoutExpired:
            qemu.kill()
            qemu.wait()
        sock.close()
        log.close()
        console.close()
        shutil.rmtree(tmp, ignore_errors=True)
    for c in checks:
        results.setdefault(c, (False, "no result (timed out or VM stopped)"))
    return results


def key_hygiene(log_path):
    """The OpenRouter key must appear nowhere in what the VM is made from or prints.
    The kernel image and qcow2 are compressed, so a leak wouldn't show as plain
    bytes there; scan the uncompressed inputs instead."""
    key = os.environ.get("OPENROUTER_API_KEY", "")
    cfg_dir = os.environ.get("ASTA_CONFIG_DIR") or os.path.expanduser("~/.config/asta")
    try:
        with open(os.path.join(cfg_dir, "openrouter.key")) as f:
            key = key or f.read().strip()
    except FileNotFoundError:
        pass
    if len(key) < 16:
        return True, "skipped: no real key on this host (an outer proxy injects it)"
    needle = key.encode()
    build = os.path.join(ROOT, "build")
    targets = [os.path.join(build, "bin"), os.path.join(build, "kernel", "usr", "initramfs_data.cpio"),
               os.path.join(ROOT, "src", "boot", "rootfs"), os.path.join(build, "seed", "root", "usr"), log_path]
    scanned = 0
    for target in targets:
        files = [target] if os.path.isfile(target) else [
            os.path.join(d, f) for d, _, fs in os.walk(target) for f in fs]
        for path in files:
            if os.path.islink(path) or not os.path.isfile(path):
                continue
            with open(path, "rb") as f:
                if needle in f.read():
                    return False, f"key found in {path}"
            scanned += 1
    return True, f"key not found in {scanned} uncompressed inputs (binaries, initramfs, seed) or the console log"


def test(args):
    for f in ("bzImage", "asta.qcow2"):
        if not os.path.exists(os.path.join(OUT, f)):
            sys.exit(f"missing out/{f}: run host/build.sh first")
    timeout = args.timeout or (600 if kvm_usable() else 1500)
    log_path = os.path.join(OUT, "test-console.log")
    open(log_path, "wb").close()
    started = time.monotonic()

    results = {}
    dev = test_boot("dev", ["read", "write", "count"], args.model, timeout, log_path)
    results.update({f"dev/{k}": v for k, v in dev.items()})
    seeded = os.path.exists(os.path.join(ROOT, "build", "seed", "stamps", "perl"))
    wifi = os.path.exists(os.path.join(ROOT, "build", "seed", "root", "usr", "bin", "wpa_supplicant"))
    image_checks = ["read", "egress", "network", "graphics", "term", "term-result", "calc", "calc-result"] + (["seed", "console", "term-claude", "doom", "doom-result", "selfedit", "world"] if seeded else []) + (["wifi"] if wifi else [])
    image = test_boot("image", image_checks, args.model, timeout, log_path, claude_root=True if seeded else None)
    for c in image_checks:
        results[f"image/{c}"] = image[c]
    if seeded:
        # Checks that make their own generations get a fresh disk each.
        for check in ("rescue", "pkg"):
            alone = test_boot("image", [check], args.model, timeout, log_path, claude_root=True)
            results[f"image/{check}"] = alone[check]
        # Again with "no": Claude Code must then run as the unprivileged claude user.
        user = test_boot("image", ["console"], args.model, timeout, log_path, claude_root=False)
        results["image/console-user"] = user["console"]
    if seeded:
        # AstaBoot: make a second confirmed generation, then at the next boot
        # ask for the first one in words; the model must pick generation 1.
        tmp = tempfile.mkdtemp(prefix="asta-boot-")
        disk = os.path.join(tmp, "disk.qcow2")
        subprocess.run(["qemu-img", "create", "-q", "-f", "qcow2", "-b", FACTORY, "-F", "qcow2", disk], check=True)
        try:
            prep = test_boot("image", ["bootprep"], args.model, timeout, log_path, claude_root=True, disk=disk, snapshot=False)
            results["astaboot/prepare"] = prep["bootprep"]
            if prep["bootprep"][0]:
                chose = test_boot("image", ["booted"], args.model, timeout, log_path, claude_root=True, disk=disk,
                                  snapshot=False, boot_says="please boot the factory image")
                results["astaboot/chat"] = chose["booted"]
        finally:
            shutil.rmtree(tmp, ignore_errors=True)
    results["key hygiene"] = key_hygiene(log_path)

    print("\n=== results")
    for name, (ok, why) in results.items():
        print(f"  {'PASS' if ok else 'FAIL'}  {name:12} {why}")
    print(f"  ({time.monotonic() - started:.0f} s; console log in out/test-console.log)")
    return 0 if all(ok for ok, _ in results.values()) else 1


def test_install(args):
    """The live ISO installs itself onto an empty disk, which then boots."""
    if not os.path.exists(os.path.join(OUT, "asta.iso")):
        sys.exit("no out/asta.iso: run host/build-iso.sh")
    timeout = args.timeout or (900 if kvm_usable() else 3000)
    log_path = os.path.join(OUT, "test-install-console.log")
    open(log_path, "wb").close()
    tmp = tempfile.mkdtemp(prefix="asta-install-")
    disk = os.path.join(tmp, "disk.qcow2")
    empty_disk(disk)
    results = {}
    try:
        live = test_boot("iso", ["install"], args.model, timeout, log_path, disk=disk, snapshot=False)
        results["live/install"] = live["install"]
        if live["install"][0]:
            installed = test_boot("image", ["installed", "read"], args.model, timeout, log_path, disk=disk, snapshot=False)
            results["installed/boots"] = installed["installed"]
            results["installed/read"] = installed["read"]
    finally:
        shutil.rmtree(tmp, ignore_errors=True)
    print("\n=== results")
    for name, (ok, why) in results.items():
        print(f"  {'PASS' if ok else 'FAIL'}  {name:16} {why}")
    return 0 if results and all(ok for ok, _ in results.values()) else 1


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)
    sub.add_parser("preflight")
    p = sub.add_parser("run")
    p.add_argument("--dev", action="store_true", help="direct kernel boot instead of the qcow2")
    p.add_argument("--model", help="model for the native agent (must be on keyproxy's allowlist)")
    p.add_argument("--fresh", action="store_true", help="start over with a new disk (the old one is kept as .old)")
    p.add_argument("--vnc", action="store_true", help="show the screen over VNC on 127.0.0.1:5900")
    p.add_argument("--iso", action="store_true", help="boot the live ISO (out/asta.iso) with an empty disk to install onto")
    p.add_argument("--pc", action="store_true", help="boot as a plain PC (SATA, VGA, PS/2, e1000e, no virtio): the agent starts on the screen")
    p = sub.add_parser("test")
    p.add_argument("--model", help="model to test with (must be on keyproxy's allowlist)")
    p.add_argument("--timeout", type=int, help="seconds per boot")
    p = sub.add_parser("make-vm", help="make a VM for virt-manager from the built disk or ISO")
    p.add_argument("--name", default="asta", help="the VM's name (default: asta)")
    p.add_argument("--iso", action="store_true", help="the live ISO and an empty disk to install onto, instead of the built disk")
    p.add_argument("--disk-gb", type=int, default=32, help="size of the empty disk with --iso (default 32)")
    p = sub.add_parser("test-install")
    p.add_argument("--model", help="model for the agent's checks")
    p.add_argument("--timeout", type=int, help="seconds per boot")
    args = ap.parse_args()
    sys.exit({"preflight": preflight, "run": run, "test": test, "test-install": test_install, "make-vm": make_vm}[args.cmd](args))


if __name__ == "__main__":
    main()
