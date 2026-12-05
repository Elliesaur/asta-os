#!/usr/bin/env python3
"""Regression tests for keyproxy: each one reproduces a way the guest used to
get past a limit (from the M1 safety review), against a fake upstream.

Run: python3 host/tests/test_keyproxy.py
"""

import http.server
import json
import os
import socketserver
import subprocess
import sys
import tempfile
import threading
import time
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
KEYPROXY = os.path.join(os.path.dirname(HERE), "keyproxy.py")
SECRET = "test-secret"
MODEL = "amazon/ergo-1.0"
P_IN, P_OUT = 1e-6, 3e-6


class Upstream(http.server.BaseHTTPRequestHandler):
    """Fake provider. `behaviour` decides how /v1/messages answers."""
    behaviour = {}
    seen = []

    def log_message(self, *args):
        pass

    def do_GET(self):
        Upstream.seen.append(("GET", self.path, self.headers.get("Authorization")))
        if self.path == "/v1/models":
            body = json.dumps({"data": [{"id": MODEL, "pricing": {"prompt": str(P_IN), "completion": str(P_OUT)},
                                         "supported_parameters": ["tools"]}]}).encode()
            self.send_response(200)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        else:
            self.send_response(404)
            self.end_headers()

    def do_POST(self):
        length = int(self.headers.get("Content-Length", "0"))
        body = self.rfile.read(length)
        Upstream.seen.append(("POST", self.path, self.headers.get("Authorization"), body))
        b = Upstream.behaviour
        if b.get("redirect"):
            self.send_response(302)
            self.send_header("Location", "/stolen")
            self.end_headers()
            return
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for _ in range(b.get("events", 1)):
            self.wfile.write(b'data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}\n\n')
            self.wfile.flush()
            time.sleep(b.get("delay", 0))
        if "usage" in b:
            delta = {"stop_reason": "end_turn"} if b.get("stop", True) else {}
            ev = {"type": "message_delta", "delta": delta, "usage": b["usage"]}
            self.wfile.write(b"data: " + json.dumps(ev).encode() + b"\n\n")


class Server(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True


class KeyproxyTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.server = Server(("127.0.0.1", 0), Upstream)
        cls.port = cls.server.server_address[1]
        threading.Thread(target=cls.server.serve_forever, daemon=True).start()

    @classmethod
    def tearDownClass(cls):
        cls.server.shutdown()

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.cfg_dir = os.path.join(self.tmp.name, "config")
        self.state_dir = os.path.join(self.tmp.name, "state")
        os.makedirs(self.cfg_dir)
        os.makedirs(self.state_dir)
        self.set_config()
        with open(os.path.join(self.state_dir, "prices.json"), "w") as f:
            json.dump({MODEL: {"input": P_IN, "output": P_OUT, "fetched": time.time()}}, f)
        Upstream.behaviour = {}
        Upstream.seen = []

    def tearDown(self):
        self.tmp.cleanup()

    def set_config(self, **overrides):
        cfg = {"upstream": f"http://127.0.0.1:{self.port}", "daily_cap_usd": 2.0,
               "max_tokens": 1000, "max_body_bytes": 65536, "max_connections": 4}
        cfg.update(overrides)
        with open(os.path.join(self.cfg_dir, "keyproxy.json"), "w") as f:
            json.dump(cfg, f)

    def env(self):
        e = dict(os.environ)
        e.update(ASTA_CONFIG_DIR=self.cfg_dir, ASTA_STATE_DIR=self.state_dir,
                 KEYPROXY_SECRET=SECRET, OPENROUTER_API_KEY="test-key")
        for k in ("HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"):
            e.pop(k, None)
        return e

    def request(self, body, path="/v1/messages", read=True, method="POST"):
        if isinstance(body, (dict, list)):
            body = json.dumps(body)
        data = body.encode() if isinstance(body, str) else body
        raw = (f"{method} {path} HTTP/1.1\r\nx-asta-secret: {SECRET}\r\n"
               f"Content-Length: {len(data)}\r\n\r\n").encode() + data
        p = subprocess.Popen([sys.executable, KEYPROXY, "--stdio"], stdin=subprocess.PIPE,
                             stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=self.env())
        p.stdin.write(raw)
        p.stdin.flush()
        if not read:
            return p
        out, _ = p.communicate(timeout=60)
        return out.decode(errors="replace")

    def spent(self):
        files = [f for f in os.listdir(self.state_dir) if f.startswith("spend-") and f.endswith(".json")]
        if not files:
            return 0.0
        with open(os.path.join(self.state_dir, files[0])) as f:
            return json.load(f)["usd"]

    def body(self, **extra):
        b = {"model": MODEL, "max_tokens": 100, "stream": True, "messages": [{"role": "user", "content": "hi"}]}
        b.update(extra)
        return b

    # --- spend cap

    def test_clean_finish_charges_the_real_cost(self):
        Upstream.behaviour = {"usage": {"input_tokens": 10, "output_tokens": 5, "cost": 0.0001}}
        self.assertIn("200 OK", self.request(self.body()))
        self.assertAlmostEqual(self.spent(), 0.0001, places=7)

    def test_aborted_stream_keeps_the_worst_case_charge(self):
        Upstream.behaviour = {"events": 50, "delay": 0.05}
        p = self.request(self.body(), read=False)
        p.stdout.read(200)          # read a little of the reply...
        p.stdout.close()            # ...then hang up, as a guest could
        p.wait(timeout=60)
        self.assertGreater(self.spent(), 0.0)

    def test_negative_cost_cannot_lower_spend(self):
        Upstream.behaviour = {"usage": {"cost": -5.0}}
        self.request(self.body())
        self.assertGreater(self.spent(), 0.0)

    def test_non_numeric_usage_keeps_the_charge(self):
        Upstream.behaviour = {"usage": {"input_tokens": "lots", "output_tokens": None}}
        self.assertIn("200 OK", self.request(self.body()))
        self.assertGreater(self.spent(), 0.0)

    def test_parallel_requests_cannot_pass_the_cap(self):
        reserve = 0.00036   # roughly one request's worst case at these prices
        self.set_config(daily_cap_usd=reserve * 2.5, max_connections=10)
        Upstream.behaviour = {"events": 10, "delay": 0.1}
        procs = [self.request(self.body(), read=False) for _ in range(6)]
        outs = [p.communicate(timeout=60)[0].decode(errors="replace") for p in procs]
        self.assertGreaterEqual(sum("402" in o for o in outs), 3)
        self.assertLessEqual(self.spent(), reserve * 2.5 + 1e-9)

    def test_cache_tokens_are_charged(self):
        usage = {"input_tokens": 10, "output_tokens": 5, "cache_creation_input_tokens": 1000,
                 "cache_read_input_tokens": 100}
        Upstream.behaviour = {"usage": usage}
        self.assertIn("200 OK", self.request(self.body()))
        self.assertAlmostEqual(self.spent(), (10 + 2 * 1000 + 100) * P_IN + 5 * P_OUT, places=9)

    def test_unknown_token_kind_keeps_the_reservation(self):
        Upstream.behaviour = {"usage": {"input_tokens": 10, "output_tokens": 5, "server_tool_tokens": 7}}
        self.request(self.body())
        self.assertGreaterEqual(self.spent(), 100 * P_OUT)   # at least the max_tokens part of the worst case

    def test_unfinished_reply_keeps_the_reservation(self):
        # usage arrives, but the stream ends with no stop_reason or message_stop
        Upstream.behaviour = {"usage": {"input_tokens": 1, "output_tokens": 1, "cost": 0.0}, "stop": False}
        self.request(self.body())
        self.assertGreaterEqual(self.spent(), 100 * P_OUT)

    def test_nan_price_falls_back_to_the_pessimistic_price(self):
        with open(os.path.join(self.state_dir, "prices.json"), "w") as f:
            f.write('{"%s": {"input": NaN, "output": NaN, "fetched": %f}}' % (MODEL, time.time()))
        self.set_config(daily_cap_usd=0.001)   # fits the real price's worst case, not the fallback's
        self.assertIn("402", self.request(self.body()))
        self.assertFalse([s for s in Upstream.seen if s[0] == "POST"])

    def test_nan_ledger_fails_closed(self):
        day = time.strftime("%Y-%m-%d")
        with open(os.path.join(self.state_dir, f"spend-{day}.json"), "w") as f:
            f.write('{"usd": NaN}')
        self.assertIn("402", self.request(self.body()))
        self.assertFalse([s for s in Upstream.seen if s[0] == "POST"])

    # --- what gets forwarded

    def test_billable_extras_are_rejected(self):
        cached = self.body(messages=[{"role": "user", "content": [
            {"type": "text", "text": "hi", "cache_control": {"type": "ephemeral"}}]}])
        url_image = self.body(messages=[{"role": "user", "content": [
            {"type": "image", "source": {"type": "url", "url": "http://example.com/x.png"}}]}])
        server_tool = self.body(tools=[{"type": "web_search_20250305", "name": "web_search"}])
        cached_system = self.body(system=[{"type": "text", "text": "x", "cache_control": {"type": "ephemeral"}}])
        for body in (cached, url_image, server_tool, cached_system):
            self.assertIn("400", self.request(body))
        self.assertFalse([s for s in Upstream.seen if s[0] == "POST"])

    def test_duplicate_keys_are_rejected(self):
        body = ('{"model":"expensive/model","max_tokens":999999,"model":"%s","max_tokens":10,'
                '"messages":[]}' % MODEL)
        self.assertIn("400", self.request(body))
        self.assertFalse([s for s in Upstream.seen if s[0] == "POST"])

    def test_unknown_fields_are_rejected(self):
        self.assertIn("400", self.request(self.body(provider={"order": ["x"]})))
        self.assertIn("400", self.request(self.body(models=["expensive/model"])))

    def test_forwarded_body_is_reencoded(self):
        Upstream.behaviour = {"usage": {"cost": 0.0}}
        self.request(self.body())
        posted = [s for s in Upstream.seen if s[0] == "POST"]
        self.assertEqual(json.loads(posted[0][3]), json.loads(json.dumps(self.body(), sort_keys=True)))

    def test_deep_nesting_is_a_400_not_a_crash(self):
        # 20000 levels: far past Python's recursion limit, still under the body limit.
        self.assertIn("400", self.request('{"model":' + "[" * 20000 + "]" * 20000 + "}"))

    # --- the guest can't change policy

    def test_allow_route_is_gone(self):
        self.assertIn("404", self.request({"model": "expensive/model"}, path="/asta/allow"))
        path = os.path.join(self.cfg_dir, "models.json")
        if os.path.exists(path):
            with open(path) as f:
                self.assertEqual(json.load(f)["models"], [MODEL])

    # --- other limits

    def test_redirects_are_not_followed(self):
        Upstream.behaviour = {"redirect": True}
        self.request(self.body())
        self.assertFalse([s for s in Upstream.seen if s[1] == "/stolen"])
        self.assertEqual(self.spent(), 0.0)   # nothing generated: fully refunded

    def test_connection_slots_are_limited(self):
        self.set_config(max_connections=1)
        Upstream.behaviour = {"events": 20, "delay": 0.1}
        first = self.request(self.body(), read=False)
        time.sleep(1.5)
        second = self.request(self.body())
        first.communicate(timeout=60)
        self.assertIn("503", second)

    def test_idle_connections_cannot_hold_more_than_the_slots(self):
        self.set_config(max_connections=1)
        idle = subprocess.Popen([sys.executable, KEYPROXY, "--stdio"], stdin=subprocess.PIPE,
                                stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=self.env())
        time.sleep(1.0)   # connected, sends nothing
        try:
            self.assertIn("503", self.request(self.body()))
        finally:
            idle.kill()
            idle.communicate()


if __name__ == "__main__":
    unittest.main(verbosity=2)
