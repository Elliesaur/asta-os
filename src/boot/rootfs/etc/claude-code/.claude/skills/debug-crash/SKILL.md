---
name: debug-crash
description: Find out why an Asta program or service crashed, hung or misbehaves. Use for crashes, hangs and "it stopped working".
---

# Debugging on Asta

- **What changed?** `gen log` and `git -C /src log --stat -5`. If it broke after a generation, `gen rollback N` (or `--only COMPONENT`) is safe and quick.
- **Services:** `svc status`, `svc log NAME 200`, files in `/persist/var/log/`.
- **The GUI:** `asta gui status`; the compositor's errors are in the kernel console log (the host's `out/serial.log`).
- **Tracing:** `strace -f -o /tmp/t PROGRAM` (system calls), `gdb --args PROGRAM` (crashes; build with debug info by adding `debug = true` to a profile).
- **Kernel messages:** `cat /proc/kmsg` is not readable everywhere; check the host's serial log.
- **Rust panics** abort (panic = "abort"); the message is on stderr, so check the log.
- **Networking:** `asta-cli -c "show ip interface brief; show ip route"`.

Then fix the source in `/src`, add a `check` that would have caught it, and `gen build && gen switch`.
