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

A **Debian** world, for software that ships as a `.deb` or needs glibc (Alpine uses musl, so such binaries don't run there):

```
asta-world create debian deb                  # Debian's minimal root, pinned SHA-256 (84 MB unpacked)
asta-world run deb -- apt-get update
asta-world run deb -- apt-get install -y ca-certificates curl
```

Recommended packages aren't installed by default (`/etc/apt/apt.conf.d/90asta`). A `.deb` from a vendor: download it inside the world, check its published SHA-256, then `apt-get install -y /root/NAME.deb` so apt brings its dependencies. Ladybird's official Ubuntu 24.04 package installs and runs this way (find the current one in `https://download.ladybird.org/releases.json`, which lists each file's `sha256`).

**Nothing updates a world by itself.** `asta upgrade` is for Asta; what is inside a world moves only with `asta-world upgrade` (all worlds) or `asta-world upgrade NAME`, which runs the distribution's own upgrade. Do it before a browser is used for anything that matters, and say when it was last done if asked. A program installed from one downloaded `.deb` is outside that: add the vendor's apt repository if it has one (Ladybird's site says how), so the same command covers it, or install the newer package by hand.

**GUI programs run as an ordinary user, not the world's root.** `asta-world run deb --gui -- ladybird` runs as uid 1000 (`user`, home `/home/user` in the world), so a page that breaks out of a browser's own sandbox doesn't own the world. `--root` is the exception for a GUI program that must be root; without `--gui`, a run is root (that is how packages are installed) unless `--user` is given. Files a program made as root earlier (under `/root`) aren't the user's: move them to `/home/user` and `chown -R 1000:1000` them from a root run. The kernel has seccomp and Landlock, which browsers' sandboxes use; user namespaces are off on purpose, so Flatpak, bubblewrap and the part of Firefox's sandbox built on them don't work.

- A world's only network is a relay at `HTTPS_PROXY=http://127.0.0.1:3128` inside it: HTTPS on port 443 to public sites, nothing else (no DNS, no plain HTTP, no LAN). Under `host/run.sh` it leads to the host's egress proxy; in virt-manager or on real hardware `asta-world` checks and opens the connections itself. Alpine's repositories are set to the https mirror, so `apk add` works inside the world in both cases.
- `--gui` shares only Asta's Wayland socket (the app is a window like any other; it can't see the keyboard or screen otherwise). Apps from other distributions want an **XKB keymap**: make one once with `asta-world run apps -- apk add xkbcli` and `asta-world run apps -- xkbcli compile-keymap --layout us > /persist/asta/xkb.keymap`; the compositor sends it to every client from then on.
- Asta's compositor speaks core Wayland, subsurfaces, xdg_shell with popups (menus, tooltips), maximized and fullscreen windows, and server-side decorations (it draws the title bars). Firefox, Dolphin, foot and kitty run on it as ordinary windows. There is no graphics card in a world: programs draw in software (`LIBGL_ALWAYS_SOFTWARE=1` is set). If a program still fails, run it with `WAYLAND_DEBUG=1` and read what it asked for last, then pick one of the routes below before changing the compositor.

## Three ways onto the screen, least trust first

1. **A window on Asta's desktop**: `asta-world run apps --gui -- firefox`. The world gets only the display socket (inside it: `WAYLAND_DISPLAY=wayland-asta` in `/run/user`). Use this first.
2. **A desktop in one Asta window**: a compositor from the world, drawing into a single window that opens filling the screen. `asta-world run apps --gui -- sway` gives a tiling desktop with its own bar; `asta-world run apps --gui -- cage firefox` shows one program and nothing else, for one that misbehaves as a plain window. Still only the socket: nothing in the world sees the keyboard except through that window. The clipboard doesn't cross between it and Asta's windows. Asta's own keys act on that window, not inside it: Ctrl+Alt+M and Ctrl+Alt+F fill the screen or not, Ctrl+Alt+Left/Right/Up/Down snap it.
3. **A desktop that owns the screen** (below): the world's compositor replaces Asta's. It sees every key and can show and type into Asta's own windows, the coding agent's terminal among them, so that world is trusted as much as Asta itself. Only when the person asks for it.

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

A session world is as trusted as Asta itself: it gets the display and input devices (it is the compositor, so it sees every key), and Asta's own programs can be its windows. If the session exits three times in a row within seconds, Asta's own desktop starts in its place; `asta gui status` says so, and `asta gui stop; asta gui start` tries the session again. KWin also needs a seat manager (start `seatd` in the world first, e.g. make the session script run `seatd -g video &` before Plasma) and software rendering (mesa's llvmpipe). It is slow without KVM. To go back: `asta set gui-session /asta/asta-compositor`.

Limits today: no user namespaces (the kernel has them off), so a world's root is root over the world's files; a world's disk use isn't capped; worlds aren't in the capability diff yet. A KDE session is a recipe, untested here: if KWin needs a capability a world doesn't keep, say so rather than loosening the sandbox. Only install software the person asked for.
