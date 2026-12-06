---
name: world-software
description: Install software from another distribution (Alpine first) into a world, run its programs, show its GUI apps on Asta's desktop, or run a whole desktop such as KDE Plasma from it. Use when asked for software Asta doesn't build itself.
---

# Worlds: other distributions' software

Asta builds its own base from source. For big existing software (browsers, office suites, KDE), use a **world**: a distribution's root filesystem in `/persist/worlds/NAME`, entered with its own namespaces (mount, PID, network, hostname, IPC), a small /dev of its own, read-only /sys and /proc/sys, and only a few capabilities: root inside a world can manage its own files and processes, nothing outside it.

```
asta-world create alpine apps                 # Alpine's minirootfs, pinned SHA-256, from AARNet
asta-world run apps -- apk add firefox        # Alpine's own package manager
asta-world run apps --gui -- firefox          # a Wayland app on Asta's desktop (asta gui start first)
asta-world list
asta-world delete apps
```

- A world's only network is a relay at `HTTPS_PROXY=http://127.0.0.1:3128` inside it: HTTPS on port 443 to public sites, nothing else (no DNS, no plain HTTP, no LAN). Under `host/run.sh` it leads to the host's egress proxy; in virt-manager or on real hardware `asta-world` checks and opens the connections itself. Alpine's repositories are set to the https mirror, so `apk add` works inside the world in both cases.
- `--gui` shares only Asta's Wayland socket (the app is a window like any other; it can't see the keyboard or screen otherwise). Apps from other distributions want an **XKB keymap**: make one once with `asta-world run apps -- apk add xkbcli` and `asta-world run apps -- xkbcli compile-keymap --layout us > /persist/asta/xkb.keymap`; the compositor sends it to every client from then on.
- Asta's compositor speaks core Wayland and xdg_shell. Toolkits that need more (subsurfaces, decorations, dmabuf) may refuse to start: grow the compositor (`window-manager` skill) or run the world's own compositor as the session (below).

## A whole desktop from a world (e.g. KDE Plasma)

A world's compositor can own the screen as the GUI session:

```
asta-world create alpine kde
asta-world run kde -- apk add plasma-desktop kwin dbus seatd mesa-dri-gallium font-dejavu xkeyboard-config
asta-world session kde -- dbus-run-session startplasma-wayland
asta set gui-session /persist/worlds/kde/session
asta gui stop; asta gui start
```

**Asta's own programs in that desktop, the coding agent included.** The world's compositor serves Asta's `/run/wayland`, so programs outside the world are its windows too. The agent runs on Asta, not in the world, so a terminal from the world (foot, kitty, konsole) can't start it. Use Asta's terminal, started from an Asta shell (a text terminal, Ctrl+Alt+F1, or the serial console), not from inside the world:

```
ls /run/wayland                                  # the socket's name: wayland-0 or wayland-1
WAYLAND_DISPLAY=wayland-1 asta-term -- claude &  # the coding agent in a window (plain `asta-term &` for a shell)
```

To have it open with the desktop, add those lines to the session script (`/persist/worlds/NAME/session`, a bash script that runs on Asta) before its `exec`, after a wait for the socket: `( until [ -S /run/wayland/wayland-1 ]; do sleep 1; done; WAYLAND_DISPLAY=wayland-1 asta-term -- claude ) &`. Worlds made before this (asta-world older than 155) kept the socket private: restart the GUI after upgrading.

A session world is trusted with more than an app: it gets the display and input devices (it is the compositor, so it sees every key). KWin also needs a seat manager (start `seatd` in the world first, e.g. make the session script run `seatd -g video &` before Plasma) and software rendering (mesa's llvmpipe). It is slow without KVM. To go back: `asta set gui-session /asta/asta-compositor`.

Limits today: no user namespaces (the kernel has them off), so a world's root is root over the world's files; a world's disk use isn't capped; worlds aren't in the capability diff yet. A KDE session is a recipe, untested here: if KWin needs a capability a world doesn't keep, say so rather than loosening the sandbox. Only install software the person asked for.
