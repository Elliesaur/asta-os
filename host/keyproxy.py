#!/usr/bin/env python3
"""keyproxy: the only way Asta's native agents reach a model.

The OpenRouter key lives here, on the host, and never enters the VM.

QEMU starts one keyproxy per guest connection (`guestfwd=...-cmd:...`), with
the connection on stdin/stdout (`--stdio`). Nothing listens on a host port, so
other programs on your machine can't reach it. `--listen PORT` runs it as an
ordinary local server instead, for testing with curl; only then does the
per-run secret keep other local programs out (the guest is given the secret).

Routes (guest-facing):
  GET  /health        "ok" (no secret needed)
  GET  /v1/models     the models on the allowlist
  POST /v1/messages   forwarded to the provider's Anthropic-compatible endpoint

Host-only commands (the guest can't change any of this):
  keyproxy.py --allow MODEL   add a model to the allowlist (must exist upstream, with tools)
  keyproxy.py --list          show the allowlist and today's spend

What the guest can't get past:
  - the model allowlist, the max_tokens cap and the request size limit;
  - the daily spend cap: the worst-case cost of a request is charged BEFORE it
    is forwarded, and only refunded down to the real cost when the reply
    finishes cleanly. Dropping the connection, timing out or parallel
    requests can't spend past the cap;
  - a limit on simultaneous connections;
  - only known request fields are forwarded, re-encoded from what was checked
    (duplicate JSON keys are rejected).

Settings (created with defaults on first use):
  $ASTA_CONFIG_DIR (default ~/.config/asta)
    keyproxy.json   upstream, daily_cap_usd, max_tokens, max_body_bytes, max_connections
    models.json     {"models": [...]} - the allowlist
    openrouter.key  the API key, if OPENROUTER_API_KEY isn't set
  $ASTA_STATE_DIR (default ~/.local/state/asta)
    spend-YYYY-MM-DD.json, prices.json, keyproxy.log
"""

import argparse
import datetime
import fcntl
import hmac
import json
import math
import os
import re
import signal
import socket
import socketserver
import sys
import time
import urllib.error
import urllib.request

DEFAULT_CONFIG = {
    "upstream": "https://openrouter.ai/api",
    "daily_cap_usd": 2.0,
    "max_tokens": 16384,
    "max_body_bytes": 512 * 1024,
    "max_connections": 4,
}
DEFAULT_MODELS = ["amazon/ergo-1.0"]
# Used when a model's price is unknown: deliberately pessimistic, USD per token.
FALLBACK_PRICE = {"input": 15e-6, "output": 75e-6}
PRICE_MAX_AGE = 24 * 3600
# Timeouts (OWASP Denial of Service cheat sheet: bound every read and the whole
# exchange), so a guest can't leave keyproxy processes hanging forever.
REQUEST_READ_TIMEOUT = 30      # seconds to send the whole request
CONNECTION_TIMEOUT = 900       # seconds for the whole exchange, streaming included
MAX_LOG_BYTES = 10 * 1024 * 1024
MODEL_NAME = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._:/-]{0,127}$")
API_VERSION = re.compile(r"^[0-9-]{1,20}$")
# The only request fields forwarded upstream.
FORWARDED_FIELDS = {"model", "max_tokens", "messages", "system", "tools", "tool_choice",
                    "stream", "temperature", "top_p", "top_k", "stop_sequences"}


def config_dir():
    return os.environ.get("ASTA_CONFIG_DIR") or os.path.expanduser("~/.config/asta")


def state_dir():
    return os.environ.get("ASTA_STATE_DIR") or os.path.expanduser("~/.local/state/asta")


def clean(text):
    """Make untrusted text safe for a one-line log entry."""
    return re.sub(r"[^\x20-\x7e]", "?", str(text))[:200]


def finite(x):
    return isinstance(x, (int, float)) and not isinstance(x, bool) and math.isfinite(x)


def write_json_atomic(path, data):
    tmp = f"{path}.tmp.{os.getpid()}"
    with open(tmp, "w") as f:
        json.dump(data, f, indent=2)
        f.flush()
        os.fsync(f.fileno())
    os.replace(tmp, path)


def load_json(path, default):
    try:
        with open(path) as f:
            return json.load(f)
    except FileNotFoundError:
        os.makedirs(os.path.dirname(path), exist_ok=True)
        write_json_atomic(path, default)
        return default


def settings():
    cfg = dict(DEFAULT_CONFIG)
    cfg.update(load_json(os.path.join(config_dir(), "keyproxy.json"), DEFAULT_CONFIG))
    return cfg


def models_path():
    return os.path.join(config_dir(), "models.json")


def allowlist():
    return load_json(models_path(), {"models": DEFAULT_MODELS}).get("models", [])


def api_key():
    key = os.environ.get("OPENROUTER_API_KEY")
    if key:
        return key.strip()
    try:
        with open(os.path.join(config_dir(), "openrouter.key")) as f:
            return f.read().strip()
    except FileNotFoundError:
        return None


def log(line):
    os.makedirs(state_dir(), exist_ok=True)
    path = os.path.join(state_dir(), "keyproxy.log")
    try:
        if os.path.getsize(path) > MAX_LOG_BYTES:
            os.replace(path, path + ".1")
    except FileNotFoundError:
        pass
    stamp = datetime.datetime.now().isoformat(timespec="seconds")
    with open(path, "a") as f:
        f.write(f"{stamp} {line}\n")


class Ledger:
    """Today's spend. Every change happens under an exclusive lock and is written
    atomically (temp file + rename), so a killed process can never leave a
    half-written file that reads as zero spend."""

    def __init__(self):
        os.makedirs(state_dir(), exist_ok=True)
        day = datetime.date.today().isoformat()
        self.path = os.path.join(state_dir(), f"spend-{day}.json")
        self.lock_path = self.path + ".lock"

    def _update(self, fn):
        with open(self.lock_path, "a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            try:
                with open(self.path) as f:
                    data = json.load(f)
            except FileNotFoundError:
                data = {"usd": 0.0, "requests": 0}
            if not finite(data.get("usd")):
                data["usd"] = math.inf   # unreadable spend fails closed: nothing more today
            result = fn(data)
            write_json_atomic(self.path, data)
            return result

    def spent(self):
        return self._update(lambda d: d["usd"])

    def reserve(self, usd, cap):
        """Charge `usd` now if it fits under `cap`; returns (ok, spent_after)."""
        def go(d):
            if not finite(usd) or usd < 0 or d["usd"] + usd > cap:
                return False, d["usd"]
            d["usd"] += usd
            d["requests"] += 1
            return True, d["usd"]
        return self._update(go)

    def adjust(self, delta):
        def go(d):
            if finite(delta):
                d["usd"] = max(0.0, d["usd"] + delta)
            return d["usd"]
        return self._update(go)


def take_slot(limit, prefix="slot"):
    """Hold one of `limit` connection slots for this process's lifetime (the
    lock is released by the kernel when the process exits, however it exits)."""
    os.makedirs(state_dir(), exist_ok=True)
    for i in range(limit):
        f = open(os.path.join(state_dir(), f"{prefix}-{i}.lock"), "a")
        try:
            fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
            return f
        except BlockingIOError:
            f.close()
    return None


# ------------------------------------------------------------------ upstream


class NoRedirects(urllib.request.HTTPRedirectHandler):
    """Never follow redirects: urllib would carry the Authorization header along."""

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        raise urllib.error.HTTPError(req.full_url, code, "upstream redirect refused", headers, fp)


OPENER = urllib.request.build_opener(NoRedirects)


def upstream_request(cfg, method, path, body=None, extra_headers=None):
    key = api_key()
    if not key:
        raise PermissionError("no OpenRouter key: set OPENROUTER_API_KEY or write ~/.config/asta/openrouter.key")
    headers = {"Authorization": f"Bearer {key}", "User-Agent": "asta-keyproxy"}
    if extra_headers:
        headers.update(extra_headers)
    req = urllib.request.Request(cfg["upstream"].rstrip("/") + path, data=body, headers=headers, method=method)
    return OPENER.open(req, timeout=300)


def upstream_models(cfg):
    with upstream_request(cfg, "GET", "/v1/models") as r:
        return json.load(r).get("data", [])


def price(cfg, model):
    """USD per token for `model` (input, output): cached upstream prices,
    or the pessimistic fallback when unknown."""
    path = os.path.join(state_dir(), "prices.json")
    try:
        with open(path) as f:
            cache = json.load(f)
    except (FileNotFoundError, ValueError):
        cache = {}
    entry = cache.get(model)
    if not entry or time.time() - entry.get("fetched", 0) > PRICE_MAX_AGE:
        try:
            for m in upstream_models(cfg):
                p = m.get("pricing") or {}
                try:
                    cache[m["id"]] = {"input": float(p["prompt"]), "output": float(p["completion"]),
                                      "fetched": time.time()}
                except (KeyError, TypeError, ValueError):
                    continue
            write_json_atomic(path, cache)
        except (urllib.error.URLError, OSError, ValueError, PermissionError) as e:
            log(f"price refresh failed ({clean(e)}); using cached or fallback prices")
        entry = cache.get(model)
    if not entry or not all(finite(entry.get(k)) and entry[k] >= 0 for k in ("input", "output")):
        return FALLBACK_PRICE["input"], FALLBACK_PRICE["output"]
    return entry["input"], entry["output"]


# ------------------------------------------------------------------ HTTP plumbing


def read_request(rfile, max_body):
    line = rfile.readline(8192).decode("latin-1")
    if not line:
        return None
    parts = line.split()
    if len(parts) < 2:
        raise ValueError("bad request line")
    method, path = parts[0], parts[1]
    headers = {}
    while True:
        h = rfile.readline(8192).decode("latin-1")
        if h in ("\r\n", "\n", ""):
            break
        if ":" in h:
            k, v = h.split(":", 1)
            headers[k.strip().lower()] = v.strip()
        if len(headers) > 100:
            raise ValueError("too many headers")
    length = int(headers.get("content-length", "0") or 0)
    if length < 0:
        raise ValueError("negative Content-Length")
    if length > max_body:
        return method, path, headers, None
    body = rfile.read(length) if length else b""
    if len(body) != length:
        raise ValueError("body shorter than Content-Length")
    return method, path, headers, body


def respond(wfile, status, body, content_type="application/json"):
    if isinstance(body, (dict, list)):
        body = json.dumps(body).encode()
    elif isinstance(body, str):
        body = body.encode()
    reason = {200: "OK", 400: "Bad Request", 401: "Unauthorized", 402: "Payment Required",
              403: "Forbidden", 404: "Not Found", 413: "Payload Too Large",
              502: "Bad Gateway", 503: "Service Unavailable"}.get(status, "Error")
    wfile.write(f"HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\n"
                f"Content-Length: {len(body)}\r\nConnection: close\r\n\r\n".encode())
    wfile.write(body)
    wfile.flush()


def error(wfile, status, message):
    respond(wfile, status, {"type": "error", "error": {"type": "keyproxy_error", "message": message}})


def no_duplicates(pairs):
    seen = {}
    for k, v in pairs:
        if k in seen:
            raise ValueError(f"duplicate JSON key {clean(k)!r}")
        seen[k] = v
    return seen


def parse_json(body):
    try:
        return json.loads(body, object_pairs_hook=no_duplicates)
    except RecursionError:
        raise ValueError("JSON nested too deeply")


# ------------------------------------------------------------------ routes


def handle(rfile, wfile, secret, request_read=lambda: None):
    cfg = settings()
    # A connection slot comes first, before reading anything: idle or slow
    # connections must not be able to pile up host processes.
    slot = take_slot(int(cfg["max_connections"]))
    if slot is None:
        log("refused: too many simultaneous connections")
        return error(wfile, 503, "too many simultaneous connections; try again shortly")
    try:
        return serve(rfile, wfile, secret, cfg, request_read)
    finally:
        slot.close()


def serve(rfile, wfile, secret, cfg, request_read):
    try:
        req = read_request(rfile, cfg["max_body_bytes"])
    except ValueError as e:
        return error(wfile, 400, str(e))
    if req is None:
        return
    request_read()
    method, path, headers, body = req
    route = path.split("?", 1)[0]

    if method == "GET" and route == "/health":
        return respond(wfile, 200, "ok\n", "text/plain")

    given = headers.get("x-asta-secret", "")
    if not secret or not hmac.compare_digest(given.encode(), secret.encode()):
        log(f"refused {clean(method)} {clean(route)}: bad or missing secret")
        return error(wfile, 401, "missing or wrong x-asta-secret")
    if body is None:
        return error(wfile, 413, f"request body over {cfg['max_body_bytes']} bytes")

    try:
        if method == "GET" and route == "/v1/models":
            return respond(wfile, 200, {"data": [{"id": m} for m in allowlist()]})
        if method == "POST" and route == "/v1/messages":
            return messages(wfile, cfg, headers, body)
    except PermissionError as e:
        return error(wfile, 503, str(e))
    except (urllib.error.URLError, OSError) as e:
        log(f"upstream error on {clean(route)}: {clean(e)}")
        return error(wfile, 502, "upstream unreachable")
    return error(wfile, 404, f"no route {clean(method)} {clean(route)}")


def messages(wfile, cfg, headers, body):
    try:
        req = parse_json(body)
    except ValueError as e:
        return error(wfile, 400, f"bad JSON: {e}")
    if not isinstance(req, dict):
        return error(wfile, 400, "body must be a JSON object")
    problem = validate(req)
    if problem:
        return error(wfile, 400, problem)
    model = req.get("model")
    if not isinstance(model, str) or model not in allowlist():
        return error(wfile, 403, f"model {clean(model)!r} is not on the allowlist "
                     f"(on the host: host/keyproxy.py --allow MODEL)")
    max_tokens = req.get("max_tokens", 0)
    # bool is a subclass of int in Python, so rule it out explicitly.
    if isinstance(max_tokens, bool) or not isinstance(max_tokens, int) or not 0 < max_tokens <= cfg["max_tokens"]:
        return error(wfile, 400, f"max_tokens must be between 1 and {cfg['max_tokens']}")
    version = headers.get("anthropic-version", "2023-06-01")
    if not API_VERSION.match(version):
        return error(wfile, 400, "bad anthropic-version header")

    # Re-encode exactly what was checked; never forward the guest's raw bytes.
    outgoing = json.dumps({k: req[k] for k in sorted(req)}).encode()

    # Charge the worst case before forwarding: every input byte as a token, plus
    # max_tokens of output. Refunded down to the real cost only on a clean finish.
    p_in, p_out = price(cfg, model)
    reserved = len(outgoing) * p_in + max_tokens * p_out
    ledger = Ledger()
    ok, spent = ledger.reserve(reserved, float(cfg["daily_cap_usd"]))
    if not ok:
        log(f"refused {clean(model)}: ${reserved:.4f} would pass the daily cap "
            f"(${spent:.4f} of ${float(cfg['daily_cap_usd']):.2f} spent)")
        return error(wfile, 402, f"daily spend cap of ${float(cfg['daily_cap_usd']):.2f} reached")
    log(f"{clean(model)} reserved ${reserved:.6f} (today ${spent:.4f})")

    fwd = {"Content-Type": "application/json", "anthropic-version": version}
    try:
        upstream = upstream_request(cfg, "POST", "/v1/messages", outgoing, fwd)
    except urllib.error.HTTPError as e:
        ledger.adjust(-reserved)   # nothing was generated
        detail = e.read()[:4096]
        log(f"{clean(model)} upstream HTTP {e.code}; reservation refunded")
        return respond(wfile, e.code, detail)
    except urllib.error.URLError as e:
        # Refund only when the provider was never reached (no connection made);
        # anything later may already have been billed, so the charge stays.
        if isinstance(e.reason, (ConnectionRefusedError, socket.gaierror)):
            ledger.adjust(-reserved)
        raise

    # From here on, anything but a clean finish keeps the full reservation charged.
    usage = {}
    finished = False   # saw the reply's end (message_stop or a stop_reason)
    with upstream:
        ctype = upstream.headers.get("Content-Type", "application/json")
        wfile.write(f"HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nConnection: close\r\n\r\n".encode())
        wfile.flush()
        pending = b""
        while True:
            chunk = upstream.read1(65536)
            if not chunk:
                break
            wfile.write(chunk)
            wfile.flush()
            pending += chunk
            *lines, pending = pending.split(b"\n")
            for line in lines:
                if not line.startswith(b"data:"):
                    continue
                try:
                    event = json.loads(line[5:])
                except ValueError:
                    continue
                if not isinstance(event, dict):
                    continue
                if event.get("type") == "message_stop" or (event.get("delta") or {}).get("stop_reason"):
                    finished = True
                u = event.get("usage") or (event.get("message") or {}).get("usage") or {}
                if isinstance(u, dict):
                    usage.update({k: v for k, v in u.items() if v is not None})
            if len(pending) > 1024 * 1024:
                pending = b""   # no line that long carries usage
        if pending.strip().startswith(b"{"):
            try:  # non-streamed reply
                reply = json.loads(pending)
                u = reply.get("usage") or {}
                if isinstance(u, dict):
                    usage.update(u)
                finished = finished or bool(reply.get("stop_reason"))
            except (ValueError, AttributeError):
                pass

    if not finished:
        log(f"{clean(model)} reply never finished; keeping the full ${reserved:.6f} charge")
        return
    actual = reported_cost(usage, p_in, p_out)
    if actual is None:
        log(f"{clean(model)} reported no usable cost; keeping the full ${reserved:.6f} charge")
        return
    # Settle: refund the unused part of the reservation (or charge the rest if
    # the reply somehow cost more than the worst case).
    total = ledger.adjust(actual - reserved)
    log(f"{clean(model)} in={clean(usage.get('input_tokens'))} out={clean(usage.get('output_tokens'))} "
        f"cost=${actual:.6f} today=${total:.4f}")


# How each kind of reported token is priced, as a multiple of the input or
# output price. Cache writes are priced high on purpose (providers charge
# 1.25-2x); any other kind of token keeps the full reservation charged.
TOKEN_PRICES = {"input_tokens": ("in", 1.0), "output_tokens": ("out", 1.0),
                "cache_creation_input_tokens": ("in", 2.0), "cache_read_input_tokens": ("in", 1.0)}


def reported_cost(usage, p_in, p_out):
    """The reply's real cost, or None if the usage can't be trusted."""
    cost = usage.get("cost")
    if finite(cost) and cost >= 0:
        return float(cost)
    total = 0.0
    for key, value in usage.items():
        if not key.endswith("_tokens"):
            continue
        if not (isinstance(value, int) and not isinstance(value, bool) and value >= 0):
            return None
        if value == 0:
            continue
        if key not in TOKEN_PRICES:
            return None   # an unknown kind of billed token: keep the reservation
        side, factor = TOKEN_PRICES[key]
        total += value * (p_in if side == "in" else p_out) * factor
    if not all(k in usage for k in ("input_tokens", "output_tokens")):
        return None
    return total


# ------------------------------------------------------------------ request validation

TEXT_KEYS = {"type", "text"}
BLOCK_KEYS = {
    "text": {"type", "text", "citations"},
    "tool_use": {"type", "id", "name", "input"},
    "tool_result": {"type", "tool_use_id", "content", "is_error"},
    "thinking": {"type", "thinking", "signature"},
    "redacted_thinking": {"type", "data"},
}
TOOL_KEYS = {"name", "description", "input_schema", "type"}


def validate(req):
    """Only plain conversation content is forwarded: no cache_control (cache
    writes are billed separately), no URL-sourced images or documents, no
    server-side tools, no unknown fields at any level. Returns a problem or None."""
    unknown = set(req) - FORWARDED_FIELDS
    if unknown:
        return f"fields not allowed: {', '.join(sorted(clean(k) for k in unknown))}"
    msgs = req.get("messages")
    if not isinstance(msgs, list):
        return "messages must be a list"
    for m in msgs:
        if not isinstance(m, dict) or set(m) - {"role", "content"} or m.get("role") not in ("user", "assistant"):
            return "each message needs only a role (user or assistant) and content"
        problem = validate_content(m.get("content"))
        if problem:
            return problem
    system = req.get("system")
    if system is not None and not isinstance(system, str):
        if not isinstance(system, list) or not all(isinstance(b, dict) and set(b) <= TEXT_KEYS and b.get("type") == "text"
                                                   and isinstance(b.get("text"), str) for b in system):
            return "system must be text"
    tools = req.get("tools", [])
    if not isinstance(tools, list):
        return "tools must be a list"
    for tool in tools:
        if not isinstance(tool, dict) or set(tool) - TOOL_KEYS or tool.get("type", "custom") != "custom" \
                or not isinstance(tool.get("name"), str) or not isinstance(tool.get("input_schema"), dict):
            return "only custom tools (name, description, input_schema) are allowed"
    choice = req.get("tool_choice")
    if choice is not None and (not isinstance(choice, dict) or set(choice) - {"type", "name", "disable_parallel_tool_use"}
                               or choice.get("type") not in ("auto", "any", "tool", "none")):
        return "bad tool_choice"
    return None


def validate_content(content):
    if isinstance(content, str):
        return None
    if not isinstance(content, list):
        return "message content must be text or a list of blocks"
    for b in content:
        kind = b.get("type") if isinstance(b, dict) else None
        allowed = BLOCK_KEYS.get(kind)
        if allowed is None or set(b) - allowed:
            return f"content block {clean(kind)!r} isn't allowed (only text, tool use/results and thinking)"
        if kind == "text" and (not isinstance(b.get("text"), str) or b.get("citations", []) != []):
            return "text blocks must be plain text"
        if kind == "tool_result":
            inner = b.get("content", "")
            if not isinstance(inner, str) and not (isinstance(inner, list) and all(
                    isinstance(x, dict) and set(x) <= TEXT_KEYS and x.get("type") == "text" for x in inner)):
                return "tool results must be text"
    return None


# ------------------------------------------------------------------ host-only commands


def host_allow(name):
    if not MODEL_NAME.match(name):
        sys.exit("that isn't a valid model name")
    models = allowlist()
    if name in models:
        print(f"{name} is already allowed")
        return
    cfg = settings()
    found = next((m for m in upstream_models(cfg) if m.get("id") == name), None)
    if not found:
        sys.exit(f"{name} is not offered upstream")
    if "tools" not in (found.get("supported_parameters") or []):
        sys.exit(f"{name} doesn't support tool use, which the agents need")
    models.append(name)
    write_json_atomic(models_path(), {"models": models})
    log(f"allowlist: added {clean(name)} (host command)")
    print(f"allowed {name}")


def host_list():
    cfg = settings()
    print("allowed models:")
    for m in allowlist():
        print(f"  {m}")
    print(f"today: ${Ledger().spent():.4f} of ${float(cfg['daily_cap_usd']):.2f}")


# ------------------------------------------------------------------ entry points


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    mode = ap.add_mutually_exclusive_group(required=True)
    mode.add_argument("--stdio", action="store_true", help="serve one connection on stdin/stdout (QEMU guestfwd)")
    mode.add_argument("--listen", type=int, metavar="PORT", help="serve on 127.0.0.1:PORT (for testing)")
    mode.add_argument("--allow", metavar="MODEL", help="host only: add a model to the allowlist")
    mode.add_argument("--list", action="store_true", help="host only: show the allowlist and today's spend")
    args = ap.parse_args()
    if args.allow:
        return host_allow(args.allow)
    if args.list:
        return host_list()
    secret = os.environ.get("KEYPROXY_SECRET", "")

    if args.stdio:
        def give_up(_signum, _frame):
            log("connection timed out; closing it")
            os._exit(1)
        signal.signal(signal.SIGALRM, give_up)
        signal.alarm(REQUEST_READ_TIMEOUT)
        # Once the request is in, the longer limit covers the (streamed) reply.
        handle(sys.stdin.buffer, sys.stdout.buffer, secret,
               request_read=lambda: signal.alarm(CONNECTION_TIMEOUT))
        return

    class Handler(socketserver.StreamRequestHandler):
        def handle(self):
            handle(self.rfile, self.wfile, secret)

    class Server(socketserver.ThreadingTCPServer):
        allow_reuse_address = True
        daemon_threads = True

    with Server(("127.0.0.1", args.listen), Handler) as srv:
        print(f"keyproxy on 127.0.0.1:{args.listen}", file=sys.stderr)
        srv.serve_forever()


if __name__ == "__main__":
    main()
