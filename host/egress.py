#!/usr/bin/env python3
"""egress: the VM's only way out to the internet.

QEMU runs the guest's network with `restrict=on`, so the guest can reach
nothing on its own. It reaches the web through this proxy, which QEMU starts
once per guest connection (`guestfwd=tcp:10.0.2.101:3128-cmd:egress.py
--stdio`), with the connection on stdin/stdout. Nothing listens on a host port.

Only HTTPS tunnels are supported: `CONNECT host:443`. For each one:
  - the port must be 443;
  - with `"network": "allowlist"` in keyproxy.json, the host must be on
    `"egress_allow"` (a name, or ".suffix" for its subdomains); the default,
    `"open"`, allows any public site;
  - the name is resolved here, and the tunnel is refused if ANY address it
    resolves to is not public (loopback, private, link-local, CGNAT, multicast,
    QEMU's own 10.0.2.0/24, and their IPv6 forms, IPv4-mapped included).
    The connection then goes to an address that was checked;
  - every tunnel is logged (host, verdict, bytes, seconds) to egress.log.

If the host itself must use a proxy (HTTPS_PROXY in this process's
environment, honouring NO_PROXY), tunnels are chained through it to the
address checked here (CONNECT ip:443), never by name, so the proxy can't be
made to resolve the name to somewhere else. The host's own addresses and the
networks it's directly on are refused even when they're public.

Limits: at most `egress_max_connections` (default 32) tunnels at once, 30 s to
send the CONNECT request, 10 minutes without traffic, 12 hours in all.
"""

import base64
import ipaddress
import json
import subprocess
import os
import re
import select
import signal
import socket
import sys
import time
import urllib.parse
import urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import keyproxy  # noqa: E402  (shares settings, state dir and slot locks)

HEADER_TIMEOUT = 30
IDLE_TIMEOUT = 600
TOTAL_TIMEOUT = 12 * 3600
MAX_LINE = 8192
MAX_HEADERS = 100
HOST_NAME = re.compile(r"^(?=.{1,253}$)([A-Za-z0-9]([A-Za-z0-9-]{0,61}[A-Za-z0-9])?)(\.[A-Za-z0-9]([A-Za-z0-9-]{0,61}[A-Za-z0-9])?)*\.?$")
# QEMU user networking's own subnet: the guest must never reach the host through it.
QEMU_NET = ipaddress.ip_network("10.0.2.0/24")
# egress_upstream_by_name: when chaining through the host's own proxy, ask it
# for the name (after checking every address it resolves to here) instead of
# the checked address. For proxies that refuse raw addresses or intercept TLS
# by name; it trusts that proxy not to resolve the name somewhere private.
DEFAULTS = {"network": "open", "egress_allow": [], "egress_max_connections": 32, "egress_upstream_by_name": False}


def log(line):
    path = os.path.join(keyproxy.state_dir(), "egress.log")
    try:
        os.makedirs(keyproxy.state_dir(), exist_ok=True)
        if os.path.exists(path) and os.path.getsize(path) > keyproxy.MAX_LOG_BYTES:
            os.replace(path, path + ".1")
        with open(path, "a") as f:
            f.write(f"{time.strftime('%Y-%m-%dT%H:%M:%S')} {line}\n")
    except OSError:
        pass


def settings():
    cfg = dict(DEFAULTS)
    cfg.update({k: v for k, v in keyproxy.settings().items() if k in DEFAULTS})
    return cfg


_HOST_NETS = None


def host_networks():
    """The host's own addresses and the networks it's directly on. Even when
    they're public (a public IPv4, or IPv6 on a LAN), the guest must not reach
    them: that would be the host's own services or its LAN."""
    global _HOST_NETS
    if _HOST_NETS is not None:
        return _HOST_NETS
    nets = []
    try:
        ip = next((p for p in ("/usr/sbin/ip", "/sbin/ip", "/usr/bin/ip", "/bin/ip") if os.path.exists(p)), None)
        if ip is None:
            raise OSError("no ip command")
        out = subprocess.run([ip, "-j", "addr"], capture_output=True, text=True, timeout=5).stdout
        for link in json.loads(out):
            for a in link.get("addr_info", []):
                nets.append(ipaddress.ip_network(f"{a['local']}/{a['prefixlen']}", strict=False))
                nets.append(ipaddress.ip_network(a["local"]))
        if not nets:
            raise ValueError("ip listed no addresses")   # never fail open
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError):
        # No usable iproute2: read the kernel's tables directly.
        nets = []
        try:
            with open("/proc/net/if_inet6") as f:
                for line in f:
                    p = line.split()
                    addr = ipaddress.IPv6Address(int(p[0], 16))
                    nets += [ipaddress.ip_network(f"{addr}/{int(p[2], 16)}", strict=False), ipaddress.ip_network(addr)]
        except (OSError, ValueError, IndexError):
            pass
        try:
            with open("/proc/net/route") as f:
                for line in list(f)[1:]:
                    p = line.split()
                    dest, mask = int(p[1], 16), int(p[7], 16)
                    if p[2] == "00000000" and mask:   # directly connected
                        to_ip = lambda v: ipaddress.IPv4Address(v.to_bytes(4, "little"))
                        nets.append(ipaddress.ip_network(f"{to_ip(dest)}/{to_ip(mask)}", strict=False))
        except (OSError, ValueError, IndexError):
            pass
        try:
            for addr in socket.gethostbyname_ex(socket.gethostname())[2]:
                nets.append(ipaddress.ip_network(addr))
        except OSError:
            pass
    _HOST_NETS = nets
    return nets


SITE_LOCAL = ipaddress.ip_network("fec0::/10")


def address_allowed(ip):
    """Only public unicast addresses, never the host's own or its LAN's.
    IPv4-mapped IPv6 is judged as IPv4."""
    if isinstance(ip, ipaddress.IPv6Address) and ip.ipv4_mapped is not None:
        ip = ip.ipv4_mapped
    if isinstance(ip, ipaddress.IPv4Address) and ip in QEMU_NET:
        return False
    if isinstance(ip, ipaddress.IPv6Address) and ip in SITE_LOCAL:
        return False
    nets = host_networks()
    if not nets:
        return False   # can't tell the host's own networks apart: fail closed
    if any(ip.version == n.version and ip in n for n in nets):
        return False
    return ip.is_global and not (ip.is_multicast or ip.is_reserved or ip.is_loopback or ip.is_link_local
                                 or ip.is_private or ip.is_unspecified)


def host_allowed(host, cfg):
    if cfg.get("network", "open") == "open":
        return True
    name = host.rstrip(".").lower()
    for entry in cfg.get("egress_allow", []):
        entry = str(entry).lower()
        if entry.startswith(".") and (name.endswith(entry) or name == entry[1:]):
            return True
        if name == entry:
            return True
    return False


def parse_target(target):
    """host:port from a CONNECT line. Returns (host, port, literal_ip_or_None)."""
    if target.startswith("["):
        inner, sep, rest = target[1:].partition("]")
        if not sep or not rest.startswith(":"):
            raise ValueError("bad IPv6 target")
        host, port = inner, rest[1:]
        literal = ipaddress.IPv6Address(host)
    else:
        host, sep, port = target.rpartition(":")
        if not sep:
            raise ValueError("target needs a port")
        try:
            literal = ipaddress.IPv4Address(host)
        except ValueError:
            literal = None
            if not HOST_NAME.match(host):
                raise ValueError("bad host name")
    if not port.isdigit() or not 0 < int(port) < 65536:
        raise ValueError("bad port")
    return host, int(port), literal


def resolve(host, literal):
    """Every address `host` resolves to; refused unless ALL are public."""
    if literal is not None:
        addrs = [literal]
    else:
        infos = socket.getaddrinfo(host, 443, type=socket.SOCK_STREAM)
        addrs = []
        for family, _, _, _, sockaddr in infos:
            ip = ipaddress.ip_address(sockaddr[0].split("%")[0])
            if ip not in addrs:
                addrs.append(ip)
    if not addrs:
        raise PermissionError("name doesn't resolve")
    bad = [str(a) for a in addrs if not address_allowed(a)]
    if bad:
        raise PermissionError(f"resolves to a non-public address ({', '.join(bad[:3])})")
    return addrs


def upstream_proxy(host):
    """The host's own HTTPS proxy for `host`, honouring NO_PROXY, or None."""
    proxies = urllib.request.getproxies_environment()
    url = proxies.get("https")
    if not url or urllib.request.proxy_bypass_environment(host, proxies):
        return None
    return urllib.parse.urlsplit(url if "://" in url else "http://" + url)


def is_literal(host):
    try:
        ipaddress.ip_address(host.strip("[]"))
        return True
    except ValueError:
        return False


def upstream_by_name(cfg):
    return bool(cfg.get("egress_upstream_by_name")) or os.environ.get("ASTA_EGRESS_UPSTREAM_BY_NAME") == "1"


def open_tunnel(host, addrs, by_name=False):
    """(socket, bytes already received) for host:443, directly or through the
    host's proxy. Through a proxy, the tunnel is to the address checked here,
    never the name, so the proxy can't resolve it somewhere else (DNS
    rebinding). The TLS server name inside the tunnel is unaffected."""
    proxy = upstream_proxy(host)
    if proxy is None:
        last = None
        for ip in addrs:
            try:
                return socket.create_connection((str(ip), 443), timeout=20), b""
            except OSError as e:
                last = e
        raise last or OSError("no address to connect to")
    sock = socket.create_connection((proxy.hostname, proxy.port or 80), timeout=20)
    ip = addrs[0]
    if by_name and not is_literal(host):
        target = f"{host}:443"
    else:
        target = f"[{ip}]:443" if ip.version == 6 else f"{ip}:443"
    req = f"CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n"
    if proxy.username:
        cred = f"{urllib.parse.unquote(proxy.username)}:{urllib.parse.unquote(proxy.password or '')}"
        req += f"Proxy-Authorization: Basic {base64.b64encode(cred.encode()).decode()}\r\n"
    sock.sendall((req + "\r\n").encode())
    reply = b""
    while b"\r\n\r\n" not in reply:
        chunk = sock.recv(4096)
        if not chunk or len(reply) > 65536:
            raise OSError("upstream proxy closed the tunnel")
        reply += chunk
    first = reply.split(b"\r\n", 1)[0]
    status = first.split()
    if len(status) < 2 or status[1] != b"200":
        raise OSError(f"upstream proxy said {first[:100]!r}")
    head, _, extra = reply.partition(b"\r\n\r\n")
    return sock, extra


def read_line(rfd, buf):
    """One CRLF/LF-terminated line from fd `rfd`, at most MAX_LINE bytes."""
    while b"\n" not in buf:
        if len(buf) > MAX_LINE:
            raise ValueError("line too long")
        chunk = os.read(rfd, 4096)
        if not chunk:
            raise EOFError
        buf += chunk
    line, _, rest = buf.partition(b"\n")
    if len(line) > MAX_LINE:
        raise ValueError("line too long")
    return line.rstrip(b"\r").decode("latin-1"), rest


def reply(wfd, status, reason):
    body = f"{reason}\n".encode()
    os.write(wfd, f"HTTP/1.1 {status} {reason}\r\nContent-Length: {len(body)}\r\nConnection: close\r\n\r\n".encode() + body)


def splice(rfd, wfd, sock, early_up, early_down):
    """Copy bytes both ways until either side closes or goes idle."""
    up = down = 0
    if early_up:
        sock.sendall(early_up)
        up += len(early_up)
    if early_down:
        os.write(wfd, early_down)
        down += len(early_down)
    sock.setblocking(True)
    sfd = sock.fileno()
    guest_open = True
    while True:
        watch = [rfd, sfd] if guest_open else [sfd]
        ready, _, _ = select.select(watch, [], [], IDLE_TIMEOUT)
        if not ready:
            return up, down, "idle"
        if guest_open and rfd in ready:
            data = os.read(rfd, 65536)
            if data:
                sock.sendall(data)
                up += len(data)
            else:
                # The guest is done sending; pass that on and keep relaying
                # the server's reply until it closes too.
                guest_open = False
                sock.shutdown(socket.SHUT_WR)
        if sfd in ready:
            data = sock.recv(65536)
            if not data:
                return up, down, "server closed"
            view = memoryview(data)
            while view:
                n = os.write(wfd, view)
                view = view[n:]
            down += len(data)


def serve(rfd, wfd, request_read=lambda: None):
    cfg = settings()
    slot = keyproxy.take_slot(int(cfg["egress_max_connections"]), prefix="egress-slot")
    if slot is None:
        log("refused: too many tunnels at once")
        return reply(wfd, 503, "Too many connections")
    try:
        buf = b""
        try:
            line, buf = read_line(rfd, buf)
            for _ in range(MAX_HEADERS + 1):
                header, buf = read_line(rfd, buf)
                if header == "":
                    break
            else:
                return reply(wfd, 400, "Too many headers")
        except EOFError:
            return
        except ValueError:
            return reply(wfd, 400, "Bad request")
        request_read()
        parts = line.split(" ")
        if len(parts) != 3 or not parts[2].startswith("HTTP/1."):
            return reply(wfd, 400, "Bad request")
        method, target = parts[0], parts[1]
        if method != "CONNECT":
            log(f"refused {keyproxy.clean(method)}: only CONNECT (HTTPS) is supported")
            return reply(wfd, 405, "Only HTTPS (CONNECT) is supported")
        try:
            host, port, literal = parse_target(target)
        except ValueError as e:
            return reply(wfd, 400, f"Bad target: {e}")
        shown = keyproxy.clean(f"{host}:{port}")
        if port != 443:
            log(f"refused {shown}: only port 443")
            return reply(wfd, 403, "Only port 443 is allowed")
        if not host_allowed(host, cfg):
            log(f"refused {shown}: not on egress_allow")
            return reply(wfd, 403, "Host not on the allowlist")
        try:
            addrs = resolve(host, literal)
        except PermissionError as e:
            log(f"refused {shown}: {e}")
            return reply(wfd, 403, "Destination not allowed")
        except OSError as e:
            log(f"refused {shown}: {keyproxy.clean(e)}")
            return reply(wfd, 502, "Name does not resolve")
        started = time.monotonic()
        try:
            opened = open_tunnel(host, addrs, by_name=upstream_by_name(cfg))
        except OSError as e:
            log(f"failed {shown}: {keyproxy.clean(e)}")
            return reply(wfd, 502, "Could not connect")
        sock, early_down = opened
        with sock:
            os.write(wfd, b"HTTP/1.1 200 Connection established\r\n\r\n")
            up, down, why = splice(rfd, wfd, sock, buf, early_down)
        log(f"tunnel {shown}: {up} bytes up, {down} down, {time.monotonic() - started:.0f} s ({why})")
    finally:
        slot.close()


def main():
    if sys.argv[1:] != ["--stdio"]:
        sys.exit("usage: egress.py --stdio   (QEMU starts it; see the top of this file)")

    def give_up(_signum, _frame):
        log("connection timed out; closing it")
        os._exit(1)

    signal.signal(signal.SIGALRM, give_up)
    signal.alarm(HEADER_TIMEOUT)
    try:
        serve(0, 1, request_read=lambda: signal.alarm(TOTAL_TIMEOUT))
    except (BrokenPipeError, ConnectionResetError):
        pass


if __name__ == "__main__":
    main()
