"""Sound, end to end: the image boots with an HD Audio card (as virt-manager
adds) whose output QEMU records to a WAV file; `asta play --tone` plays a
one-second 440 Hz tone; after a clean power-off the recording must hold it.

Run: host/test.sh sound (after host/build.sh). Logs: out/test-sound-*.
"""
import array, os, re, secrets, subprocess, sys, tempfile, time, wave
# HERE is host/: the scripts these tests drive live there.
TESTS = os.path.dirname(os.path.abspath(__file__))
HERE = os.path.dirname(TESTS)
sys.path[:0] = [HERE, TESTS]
import asta
from upgrade_kit import FIRST_BOOT
OUT = asta.OUT

d = tempfile.mkdtemp(prefix="asta-sound-")
disk = f"{d}/disk.qcow2"
subprocess.run(["qemu-img", "create", "-q", "-f", "qcow2", "-b", asta.FACTORY, "-F", "qcow2", disk], check=True)
recording = os.path.join(OUT, "test-sound.wav")
sock = f"{d}/ttyS0.sock"
cmd = asta.qemu_command("image", secrets.token_hex(16), {}, console=f"socket,path={asta.qemu_arg(sock)},server=on,wait=on", disk=disk,
                        log=f"file,path={asta.qemu_arg(os.path.join(OUT, 'test-sound-ttyS1.log'))}", audio=recording)
q = subprocess.Popen(cmd, stdin=subprocess.DEVNULL, stdout=open(os.path.join(OUT, "test-sound-qemu.log"), "wb"), stderr=subprocess.STDOUT)
con = asta.Console(sock, os.path.join(OUT, "test-sound-ttyS0.log"), q, list(FIRST_BOOT))
results = {}

def run(command, timeout=120):
    """Type a command; its output and exit code (the marker's digits only
    appear in the output, never in the echoed command)."""
    start = len(con.text())
    con.type(f"{command}; echo SOUNDEND-$?-X\r")
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        m = re.search(r"SOUNDEND-(\d+)-X", con.text()[start:])
        if m:
            return con.text()[start:start + m.start()], int(m.group(1))
        time.sleep(0.5)
    return con.text()[start:], None

try:
    end = time.monotonic() + 600
    while "root@asta" not in con.text() and time.monotonic() < end:
        time.sleep(1)
    assert "root@asta" in con.text(), "no shell"
    time.sleep(2)
    out, code = run("ls /dev/snd && asta play --tone")
    results["asta play --tone plays on the HD Audio card"] = (code == 0 and "pcmC0D0p" in out, out[-300:])
    out, code = run("asta play /nonexistent.wav")
    results["a missing file is an error"] = (code not in (0, None), out[-200:])
    con.type("echo poweroff > /run/asta/init.ctl\r")
    try:
        q.wait(timeout=120)
    except subprocess.TimeoutExpired:
        q.terminate()
        q.wait(timeout=30)
    # The loudest second of the recording: loud enough, and about 440 Hz.
    with wave.open(recording) as w:
        rate, channels, width = w.getframerate(), w.getnchannels(), w.getsampwidth()
        frames = w.readframes(w.getnframes())
    assert width == 2, f"unexpected sample width {width}"
    samples = array.array("h", frames)[::channels]
    best, best_at = 0, 0
    for at in range(0, max(1, len(samples) - rate), rate // 10):
        level = max((abs(s) for s in samples[at:at + rate // 10]), default=0)
        if level > best:
            best, best_at = level, at
    window = samples[best_at:best_at + rate // 2]
    crossings = sum(1 for a, b in zip(window, window[1:]) if (a < 0) != (b < 0))
    freq = crossings / 2 / (len(window) / rate) if window else 0
    results["the recording holds the tone (loud, about 440 Hz)"] = (best > 3000 and 400 < freq < 480, f"peak {best}, about {freq:.0f} Hz, {len(samples) / rate:.1f} s recorded")
except AssertionError as e:
    results[f"setup: {e}"] = (False, "")
finally:
    try:
        q.kill()
    except Exception:
        pass

print("\n=== results")
for name, (ok, why) in results.items():
    print(f"  {'PASS' if ok else 'FAIL'}  {name}  [{why.strip()[-200:]!r}]" if not ok else f"  PASS  {name}  ({why.strip()[-80:]})" if "Hz" in str(why) else f"  PASS  {name}")
sys.exit(0 if len(results) == 3 and all(ok for ok, _ in results.values()) else 1)
