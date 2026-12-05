"""The GUI's clipboard, end to end: boots out/asta.qcow2 (a throwaway copy)
with the SPICE agent's port on a socket, where a fake SPICE host speaks
spice-protocol's vdagent messages, and drives the serial console:

- the host's clipboard only crosses on the person's gesture: `asta clip
  paste` (no window) can't read it, and `asta clip copy` isn't offered to it;
- a copy in the VM pastes in the VM (asta clip);
- Ctrl+Shift+V in asta-term pastes the host's text (QEMU sends the keys);
- dragging over text in asta-term offers it to the host, which gets it when
  it asks (QEMU moves the mouse);
- the mouse through the SPICE agent (MOUSE_STATE, as virt-manager sends it
  once the agent is attached): a left-button drag selects in the terminal;
- dragging the terminal window's corner resizes it.

Run: host/test.sh clipboard (after host/build.sh). Logs: out/test-clipboard-*.
"""
import os, socket, struct, subprocess, sys, secrets, tempfile, time, threading
# HERE is host/: the scripts these tests drive live there.
TESTS = os.path.dirname(os.path.abspath(__file__))
HERE = os.path.dirname(TESTS)
sys.path[:0] = [HERE, TESTS]
import asta
d = tempfile.mkdtemp(prefix="asta-clip-")
OUT = asta.OUT
con, spice = f"{d}/ttyS0.sock", f"{d}/spice.sock"
cmd = asta.qemu_command("image", secrets.token_hex(16), {}, console=f"socket,path={con},server=on,wait=on",
                        log=f"file,path={OUT}/test-clipboard-ttyS1.log")
mon = f"{d}/mon.sock"
cmd += ["-monitor", f"unix:{mon},server=on,wait=off", "-snapshot", "-chardev", f"socket,id=spice,path={spice},server=on,wait=off",
        "-device", "virtserialport,chardev=spice,name=com.redhat.spice.0"]
q = subprocess.Popen(cmd, stdin=subprocess.DEVNULL, stdout=open(f"{d}/qemu.log", "w"), stderr=subprocess.STDOUT)

# --- the serial console
time.sleep(0.5)
s = None
while s is None:
    try:
        s = socket.socket(socket.AF_UNIX); s.connect(con)
    except OSError:
        s = None; time.sleep(0.2)
seen = b""
lock = threading.Lock()
def reader():
    global seen
    while True:
        try: data = s.recv(65536)
        except OSError: return
        if not data: return
        with lock: seen += data
        open(f"{OUT}/test-clipboard-ttyS0.log", "ab").write(data)
        if b"\x1b[6n" in data: s.sendall(b"\x1b[40;120R")
threading.Thread(target=reader, daemon=True).start()
def wait_for(text, secs):
    end = time.time() + secs
    while time.time() < end:
        with lock:
            if text.encode() in seen: return True
        time.sleep(0.3)
    return False
def say(text):
    for ch in text.encode():
        s.sendall(bytes([ch])); time.sleep(0.01)
def mark():
    with lock: return len(seen)
def after(m):
    with lock: return seen[m:].decode(errors="replace")

# --- the fake SPICE host
def chunk(kind, data):
    msg = struct.pack("<IIQI", 1, kind, 0, len(data)) + data
    return struct.pack("<II", 1, len(msg)) + msg
host_msgs = []
host_answer = [b"hello-from-host"]
hs = None
def host_reader():
    global hs
    while hs is None:
        try:
            x = socket.socket(socket.AF_UNIX); x.connect(spice); hs = x
        except OSError: time.sleep(0.2)
    buf = b""
    while True:
        try: data = hs.recv(65536)
        except OSError: return
        if not data: return
        buf += data
        while len(buf) >= 8:
            port, size = struct.unpack("<II", buf[:8])
            if len(buf) < 8 + size: break
            body, buf = buf[8:8 + size], buf[8 + size:]
            proto, kind, _, n = struct.unpack("<IIQI", body[:20])
            host_msgs.append((kind, body[20:20 + n]))
            if kind == 8:  # CLIPBOARD_REQUEST from the guest: answer with our text
                hs.sendall(chunk(4, struct.pack("<I", 1) + host_answer[0]))
threading.Thread(target=host_reader, daemon=True).start()

results = {}
for f in ("test-clipboard-ttyS0.log", "test-clipboard-ttyS1.log"):
    open(os.path.join(OUT, f), "wb").close()
try:
    assert wait_for("Coding agent [1]: ", 300), "no first-boot question"
    say("5\r"); assert wait_for("[Y/n] ", 30); say("y\r")
    assert wait_for("[UTC]: ", 30); say("\r")
    assert wait_for("# ", 60), "no shell"
    say("asta gui start; sleep 8; asta gui status\r")
    assert wait_for("on: ", 90), "GUI didn't start"
    time.sleep(3)
    results["agent announced capabilities"] = any(k == 6 for k, _ in host_msgs)
    # A program (no window, no gesture) can't reach the host's clipboard.
    say("printf hello-from-guest | asta clip copy; echo copied=$?\r")
    assert wait_for("copied=", 30)
    time.sleep(2)
    results["asta clip copy is not offered to the host"] = not any(k == 7 for k, _ in host_msgs)
    hs.sendall(chunk(7, struct.pack("<I", 1)))   # the host copies something
    time.sleep(2)
    m = mark()
    say("echo [$(asta clip paste)]\r")
    wait_for("]", 20); time.sleep(2)
    results["asta clip paste can't read the host's clipboard"] = "[hello-from-host]" not in after(m) and not any(k == 8 for k, _ in host_msgs)
    # Inside the VM: a guest copy, pasted in the guest.
    say("printf inside | asta clip copy; echo [$(asta clip paste)]\r")
    results["guest copy: guest paste"] = wait_for("[inside]", 20)
    # The terminal: paste the host's text with Ctrl+Shift+V, then Enter.
    hs.sendall(chunk(7, struct.pack("<I", 1)))   # host grabs again
    # Change what the host answers: a command for bash.
    host_answer[0] = b"touch /tmp/pasted-in-term"
    say("WAYLAND_DISPLAY=wayland-0 asta-term -- /usr/bin/bash --norc -i >/dev/null 2>&1 & sleep 12; echo started\r")
    assert wait_for("started", 60)
    asta.hmp(mon, ["sendkey ctrl-shift-v"]); time.sleep(4)
    asta.hmp(mon, ["sendkey ret"]); time.sleep(3)
    asta.screendump(mon, f"{OUT}/test-clipboard-term.png")
    m = mark()
    say("ls /tmp/pasted-in-term && echo PASTED-OK\r")
    results["terminal: Ctrl+Shift+V pastes the host's text"] = wait_for("PASTED-OK", 15)
    # Drag over the terminal's first prompt ("bash-5.3#"): offered to the host.
    grabs = sum(1 for k, _ in host_msgs if k == 7)
    # HMP's mouse_move is relative (the PS/2 mouse), and QEMU sends at most
    # ~256 pixels per packet, the rest only with the next event: small steps
    # with pauses, to the top-left corner first, then to the text, then drag.
    def move(dx, dy):
        while dx or dy:
            sx, sy = max(-100, min(100, dx)), max(-100, min(100, dy))
            asta.hmp(mon, [f"mouse_move {sx} {sy}"]); time.sleep(0.15)
            dx, dy = dx - sx, dy - sy
    move(-1500, -1000)
    move(89, 102)
    asta.hmp(mon, ["mouse_button 1"]); time.sleep(0.3)
    move(40, 0)
    move(36, 0)
    asta.hmp(mon, ["mouse_button 0"]); time.sleep(3)
    asta.screendump(mon, f"{OUT}/test-clipboard-drag.png")
    results["terminal drag: offered to the host"] = sum(1 for k, _ in host_msgs if k == 7) > grabs
    hs.sendall(chunk(8, struct.pack("<I", 1)))   # the host pastes
    time.sleep(3)
    got = [data for k, data in host_msgs if k == 4]
    results["terminal drag: the host receives the text"] = bool(got) and got[-1][4:].startswith(b"bash")
    # The same through the SPICE agent's mouse: absolute pixels, the agent's
    # button bits (VD_AGENT_LBUTTON_MASK is 1 << 1).
    def agent_mouse(x, y, buttons):
        hs.sendall(chunk(1, struct.pack("<IIIB", x, y, buttons, 0))); time.sleep(0.3)
    grabs = sum(1 for k, _ in host_msgs if k == 7)
    agent_mouse(89, 121, 0); agent_mouse(89, 121, 2); agent_mouse(130, 121, 2); agent_mouse(165, 121, 2); agent_mouse(165, 121, 0)
    time.sleep(3)
    results["agent mouse: a left-button drag selects (offered to the host)"] = sum(1 for k, _ in host_msgs if k == 7) > grabs
    # Resize: the terminal's bottom-right corner, dragged up and left.
    def window_size():
        m = mark(); say("grep Terminal /run/asta/windows | cut -f4,5 | tr '\\t' x; echo size-done\r")
        wait_for("size-done\r\n", 20); time.sleep(0.5)
        found = [l for l in after(m).splitlines() if "x" in l and l.replace("x", "").strip().isdigit()]
        return found[-1].strip() if found else ""
    before = window_size()
    bw, bh = (int(v) for v in before.split("x")) if before else (0, 0)
    agent_mouse(80 + bw + 2, 86 + bh + 2, 0); agent_mouse(80 + bw + 2, 86 + bh + 2, 2)
    agent_mouse(80 + bw - 100, 86 + bh - 80, 2); agent_mouse(80 + bw - 200, 86 + bh - 150, 2); agent_mouse(80 + bw - 200, 86 + bh - 150, 0)
    time.sleep(3)
    after_size = window_size()
    results[f"resize: corner drag shrinks the terminal ({before} -> {after_size})"] = bool(before) and bool(after_size) and after_size != before and int(after_size.split("x")[0]) < bw
except AssertionError as e:
    results[f"setup: {e or 'a step timed out'}"] = False
finally:
    q.kill()
for k, v in results.items():
    print(("  PASS  " if v else "  FAIL  ") + k)
print("host saw message types:", sorted({k for k, _ in host_msgs}))
sys.exit(0 if len(results) == 9 and all(results.values()) else 1)
