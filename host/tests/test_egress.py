#!/usr/bin/env python3
"""Tests for the egress proxy: the guest must never reach the host, the LAN
or anything private through it, and only HTTPS tunnels go anywhere.

Run: python3 host/tests/test_egress.py
"""

import ipaddress
import json
import os
import socket
import subprocess
import sys
import tempfile
import threading
import time
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
HOST = os.path.dirname(HERE)
sys.path.insert(0, HOST)
import egress  # noqa: E402

EGRESS = os.path.join(HOST, "egress.py")


class EgressTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.cfg = os.path.join(self.tmp.name, "config")
        self.state = os.path.join(self.tmp.name, "state")
        os.makedirs(self.cfg)
        os.environ["ASTA_CONFIG_DIR"] = self.cfg
        os.environ["ASTA_STATE_DIR"] = self.state
        self.set_config()

    def tearDown(self):
        self.tmp.cleanup()

    def set_config(self, **cfg):
        with open(os.path.join(self.cfg, "keyproxy.json"), "w") as f:
            json.dump(cfg, f)

    def env(self):
        e = dict(os.environ)
        for k in ("HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"):
            e.pop(k, None)
        return e

    def connect(self, request, wait=True):
        p = subprocess.Popen([sys.executable, EGRESS, "--stdio"], stdin=subprocess.PIPE,
                             stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=self.env())
        p.stdin.write(request.encode())
        p.stdin.flush()
        if not wait:
            return p
        out, _ = p.communicate(timeout=30)
        return out.decode(errors="replace")

    def status(self, target):
        out = self.connect(f"CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n")
        return out.split("\r\n", 1)[0]

    # --- never the host, the LAN or anything private

    def test_private_and_local_destinations_are_refused(self):
        for target in ["127.0.0.1:443", "10.0.2.2:443", "10.0.2.100:443", "192.168.1.1:443", "172.16.0.1:443",
                       "100.64.0.1:443", "169.254.169.254:443", "0.0.0.0:443", "224.0.0.1:443", "localhost:443",
                       "[::1]:443", "[::ffff:10.0.2.2]:443", "[::ffff:127.0.0.1]:443", "[fe80::1]:443",
                       "[fd00::1]:443"]:
            self.assertIn("403", self.status(target), target)

    def test_address_rules(self):
        allowed = ["1.1.1.1", "160.79.104.10", "2606:4700:4700::1111"]
        refused = ["127.0.0.1", "10.0.2.15", "192.168.0.1", "100.64.1.1", "169.254.1.1", "::1", "fe80::1",
                   "fc00::1", "::ffff:192.168.1.1", "::ffff:127.0.0.1", "0.0.0.0", "255.255.255.255", "240.0.0.1"]
        for a in allowed:
            self.assertTrue(egress.address_allowed(ipaddress.ip_address(a)), a)
        for a in refused:
            self.assertFalse(egress.address_allowed(ipaddress.ip_address(a)), a)

    def test_the_hosts_own_networks_are_refused_even_if_public(self):
        real = egress._HOST_NETS
        egress._HOST_NETS = [ipaddress.ip_network("203.0.113.0/24"), ipaddress.ip_network("2001:db8:1::/64")]
        try:
            self.assertFalse(egress.address_allowed(ipaddress.ip_address("203.0.113.7")))
            self.assertFalse(egress.address_allowed(ipaddress.ip_address("2001:db8:1::5")))
            self.assertFalse(egress.address_allowed(ipaddress.ip_address("fec0::1")))
        finally:
            egress._HOST_NETS = real

    def test_a_name_with_any_private_address_is_refused(self):
        real = socket.getaddrinfo

        def fake(host, port, *a, **k):
            return [(socket.AF_INET, socket.SOCK_STREAM, 6, "", ("1.1.1.1", port)),
                    (socket.AF_INET, socket.SOCK_STREAM, 6, "", ("10.0.2.2", port))]
        socket.getaddrinfo = fake
        try:
            with self.assertRaises(PermissionError):
                egress.resolve("rebind.example", None)
        finally:
            socket.getaddrinfo = real

    # --- only HTTPS tunnels

    def test_only_port_443(self):
        self.assertIn("403", self.status("1.1.1.1:80"))
        self.assertIn("403", self.status("1.1.1.1:22"))

    def test_only_connect(self):
        out = self.connect("GET http://example.com/ HTTP/1.1\r\nHost: example.com\r\n\r\n")
        self.assertIn("405", out.split("\r\n", 1)[0])

    def test_malformed_requests(self):
        for req in ["garbage\r\n\r\n", "CONNECT nohost HTTP/1.1\r\n\r\n", "CONNECT a_b.example:443 HTTP/1.1\r\n\r\n",
                    "CONNECT [::1:443 HTTP/1.1\r\n\r\n", "CONNECT x.example:99999 HTTP/1.1\r\n\r\n",
                    "CONNECT " + "a" * 9000 + ":443 HTTP/1.1\r\n\r\n"]:
            self.assertIn("400", self.connect(req).split("\r\n", 1)[0], req[:40])

    def test_allowlist_mode(self):
        self.set_config(network="allowlist", egress_allow=[".anthropic.com", "claude.ai"])
        cfg = egress.settings()
        self.assertTrue(egress.host_allowed("api.anthropic.com", cfg))
        self.assertTrue(egress.host_allowed("claude.ai", cfg))
        self.assertFalse(egress.host_allowed("evil-anthropic.com", cfg))
        self.assertFalse(egress.host_allowed("claude.ai.evil.example", cfg))
        self.assertIn("403", self.status("example.com:443"))

    # --- limits

    def test_tunnel_slots_are_limited(self):
        self.set_config(egress_max_connections=1)
        idle = self.connect("", wait=False)      # connected, says nothing
        time.sleep(1.0)
        try:
            self.assertIn("503", self.status("1.1.1.1:443"))
        finally:
            idle.kill()
            idle.communicate()

    # --- chaining through the host's proxy: by checked address, or by name if asked

    def test_upstream_gets_the_checked_address_unless_by_name(self):
        import urllib.parse
        seen = []
        srv = socket.socket()
        srv.bind(("127.0.0.1", 0))
        srv.listen(4)

        def serve():
            for _ in range(2):
                c, _ = srv.accept()
                with c:
                    seen.append(c.recv(4096).split(b"\r\n", 1)[0].decode())
                    c.sendall(b"HTTP/1.1 200 OK\r\n\r\n")

        threading.Thread(target=serve, daemon=True).start()
        real = egress.upstream_proxy
        egress.upstream_proxy = lambda host: urllib.parse.urlparse(f"http://127.0.0.1:{srv.getsockname()[1]}")
        try:
            addrs = [ipaddress.ip_address("1.1.1.1")]
            egress.open_tunnel("one.example", addrs)[0].close()
            egress.open_tunnel("one.example", addrs, by_name=True)[0].close()
        finally:
            egress.upstream_proxy = real
            srv.close()
        self.assertEqual(seen, ["CONNECT 1.1.1.1:443 HTTP/1.1", "CONNECT one.example:443 HTTP/1.1"])

    # --- a tunnel that is allowed carries bytes both ways and is logged

    def test_tunnel_copies_both_ways(self):
        upstream, ours = socket.socketpair()

        def echo():
            with upstream:
                while True:
                    data = upstream.recv(4096)
                    if not data:
                        return
                    upstream.sendall(data.upper())

        threading.Thread(target=echo, daemon=True).start()
        real_resolve, real_open = egress.resolve, egress.open_tunnel
        egress.resolve = lambda host, literal: [ipaddress.ip_address("1.1.1.1")]
        egress.open_tunnel = lambda host, addrs, by_name=False: (ours, b"")
        guest_r, proxy_w = os.pipe()       # guest -> proxy
        proxy_r, guest_w = os.pipe()       # proxy -> guest
        try:
            os.write(proxy_w, b"CONNECT api.example.com:443 HTTP/1.1\r\n\r\nhello")
            os.close(proxy_w)
            egress.serve(guest_r, guest_w)
            os.close(guest_w)
            out = b""
            while True:
                chunk = os.read(proxy_r, 4096)
                if not chunk:
                    break
                out += chunk
        finally:
            egress.resolve, egress.open_tunnel = real_resolve, real_open
            os.close(guest_r)
            os.close(proxy_r)
        self.assertTrue(out.startswith(b"HTTP/1.1 200"))
        self.assertTrue(out.endswith(b"HELLO"))
        with open(os.path.join(self.state, "egress.log")) as f:
            self.assertIn("tunnel api.example.com:443: 5 bytes up, 5 down", f.read())


if __name__ == "__main__":
    unittest.main(verbosity=2)
