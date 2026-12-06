"""A world's network where there is no egress proxy, as under virt-manager
or on real hardware: asta-world's own relay (src/world/src/relay.rs) lets the
world reach public HTTPS sites and nothing else. One VM with an ordinary
network (QEMU user networking, not restricted, no opt/asta/egress).

It ends with asta restart and asta poweroff, which init must carry out.

Needs the internet (Alpine's mirror). Run: host/test.sh world-direct (after
host/build.sh). Logs: out/test-world-direct-*.
"""
import os, re, sys
TESTS = os.path.dirname(os.path.abspath(__file__))
sys.path[:0] = [os.path.dirname(TESTS), TESTS]
from upgrade_kit import Kit, FIRST_BOOT

k = Kit("world-direct")
EXPECTED = 19


def ask(request):
    """The relay's first reply line to a raw request sent from inside the world."""
    out, _ = k.run(f"asta-world run alp -- sh -c 'printf \"{request}\\r\\n\\r\\n\" | nc -w 20 127.0.0.1 3128 | head -n 1'", timeout=60)
    m = re.search(r"HTTP/1\.1 (\d{3})", out.split("head -n 1'")[-1])
    return m.group(1) if m else out[-200:]


error = None
try:
    k.boot(1, FIRST_BOOT, direct=True)
    out, _ = k.run("ls /sys/firmware/qemu_fw_cfg/by_name/opt/asta/")
    k.check("the VM was told of no egress proxy", "secret" in out and "egress" not in out, out)
    out, code = k.run("asta-world create alpine alp", timeout=600)
    k.check("a world is created", code == 0 and "world alp ready" in out, out)
    out, code = k.run("asta-world run alp -- apk add --no-progress wayland-utils", timeout=1200)
    k.check("apk installs a package inside the world", code == 0 and re.search(r"OK: \d+", out), out)
    out, code = k.run("asta-world run alp -- wayland-info --help", timeout=60)
    k.check("the installed program is there", "wayland-info" in out and "not found" not in out, out)
    out, _ = k.run("asta-world run alp -- sh -c 'echo ifaces=$(tail -n +3 /proc/net/dev | cut -d: -f1 | tr -d \" \" | tr \"\\n\" ,)'")
    k.check("the world still has only its loopback", "ifaces=lo," in out, out)
    k.check("a tunnel to a public site opens", ask("CONNECT dl-cdn.alpinelinux.org:443 HTTP/1.1") == "200")
    for what, request, want in [
        ("this machine's loopback is refused", "CONNECT 127.0.0.1:443 HTTP/1.1", "403"),
        ("the gateway (the host) is refused", "CONNECT 10.0.2.2:443 HTTP/1.1", "403"),
        ("a private address is refused", "CONNECT 192.168.1.1:443 HTTP/1.1", "403"),
        ("a port other than 443 is refused", "CONNECT dl-cdn.alpinelinux.org:80 HTTP/1.1", "403"),
        ("plain HTTP is refused", "GET http://dl-cdn.alpinelinux.org/ HTTP/1.1", "405"),
    ]:
        got = ask(request)
        k.check(what, got == want, f"got {got}, wanted {want}")
    out, code = k.run("asta-world create debian deb", timeout=600)
    k.check("a Debian world is created", code == 0 and "world deb ready" in out, out)
    out, code = k.run("asta-world run deb -- apt-get update", timeout=600)
    k.check("apt reaches Debian's repositories from inside it", code == 0 and "Reading package lists" in out, out)
    out, code = k.run("asta-world upgrade", timeout=900)
    k.check("asta-world upgrade runs each world's own upgrade", code == 0 and "upgrading world alp" in out and "upgrading world deb" in out, out)
    out, _ = k.run("asta-world run deb --user -- sh -c 'id -u; echo home=$HOME; touch /root/no 2>&1 | head -n 1; grep Seccomp: /proc/self/status'")
    k.check("--user runs as an ordinary user of the world", "1000" in out and "home=/home/user" in out and "denied" in out, out)
    k.check("the kernel has seccomp", "Seccomp:" in out, out)
    # A session world's compositor serves Asta's /run/wayland, so Asta's own
    # programs (asta-term with the coding agent) can be its windows.
    k.run("asta-world seat-run alp -- sh -c 'echo made-in-the-world > /run/wayland/from-world'")
    out, _ = k.run("cat /run/wayland/from-world")
    k.check("a session world's Wayland directory is Asta's", "made-in-the-world" in out, out)
    # Restart and power off, asked of init: QEMU runs with -no-reboot, so both end it.
    for n, command in [(2, "asta restart"), (3, "asta poweroff")]:
        try:
            k.restart_with(command, timeout=60, what=command)
            k.check(f"{command} stops the machine cleanly", "stopping everything" in open(k.ttys1, errors="replace").read(), "init logged no clean stop")
        except AssertionError as e:
            k.check(f"{command} stops the machine cleanly", False, str(e))
        if n == 2:
            k.boot(2, direct=True)
except AssertionError as e:
    error = str(e)
k.finish(EXPECTED, error)
