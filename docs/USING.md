# Using Asta

- [Day to day](#day-to-day)
- [The agent and the GUI together](#the-agent-and-the-gui-together)
- [Changing the system](#changing-the-system)
- [Upgrading](#upgrading)
- [When it won't start](#when-it-wont-start)

## Day to day

- **Terminals.** The coding agent starts on the main console: the screen, or
  the serial port when that's the console. Every other terminal waits for
  Enter: `tty1` to `tty6` (Alt+F1 to F6) and each serial console. Leaving the
  agent restarts it. `m` opens a menu with another agent, the rescue agent, a
  root shell, restart and power off.
- **Coding agents.** They are downloaded at first boot and never built into the
  images. Each is pinned to a version and SHA-256 in `/etc/asta/agents.conf`.
  `asta agent list` shows them and `asta agent use NAME` switches. Each signs
  in its own way. opencode and Crush can use OpenRouter, so no single vendor is
  required. The seed has no ripgrep, because it would bring 54 crates. Claude
  Code carries its own, and everything else uses GNU grep.
- **The GUI.** `asta gui start` starts it, and `asta gui on` starts it at every
  boot. It is a small Wayland compositor with Asta's own toolkit, on its own
  terminal. Ctrl+Alt+F1 to F6 go to the text terminals and Alt+F7 comes back.
  It has a terminal (`asta-term`) and a calculator. Windows snap: drag one by
  its title bar to the left or right edge for that half of the screen, or to
  the top edge to fill it, and drag it away to get its size back.
  Ctrl+Alt+Left, Right, Up and Down do the same from the keyboard. A
  double-click on a title bar, or Ctrl+Alt+M, also fills the screen, and
  Ctrl+Alt+F does it without a frame.

  Doom runs on it too: doomgeneric with Freedoom's game data, as a window on
  Asta's desktop with sound. It isn't in this repository. Ask the coding agent
  for it and it builds one in an Alpine world.

  ![Doom (Freedoom) in an Asta window](images/doom.png)
- **Clipboard.** In the GUI terminal, dragging selects and copies, and
  Ctrl+Shift+V pastes. Under virt-manager the clipboard is shared with your
  computer through SPICE, but only on your own clicks and keys. A program in the
  VM can't read or replace your clipboard. From a shell, use
  `asta clip copy|paste`.
- **Sound.** `asta play FILE.wav` plays a file and `--tone` plays a test tone.
  In virt-manager, sound comes through the SPICE viewer. If virt-manager's own
  window stays silent, open the VM with `remote-viewer "$(virsh domdisplay asta)"`
  instead, which plays the same sound.
- **Restart and power off.** `asta restart` and `asta poweroff`, as root. init
  stops everything, syncs the disks and then does it.
- **Disk space.** The root partition (`/persist`) is last on the disk and grows
  to fill it at every boot. After making the VM's disk bigger, `asta disk grow`
  grows it at once.
- **Settings.** `asta set claude-root yes|no`, `asta set timezone Area/City`
  and `asta settings`. `asta-cli` sets up the network: DHCP, static or Wi-Fi.
- **Rescue agent.** `a` in the console menu starts a root agent with its own
  model, for when the coding agent is what's broken.
- **Boot menu (AstaBoot).** It lists the confirmed generations. Enter boots the
  current one and a number boots that one. Anything else is a request in words,
  such as "boot the one before the clock app", which a model turns into a
  generation.
- **Worlds.** `asta-world create alpine NAME`, then
  `asta-world run NAME -- apk add ...`, runs Alpine's software in its own
  namespaces. `asta-world create debian NAME` makes a Debian one, for
  software that ships as a `.deb` or needs glibc (`apt` works in it).
  Nothing updates a world by itself: `asta-world upgrade` runs each
  distribution's own upgrade.
  A world's only network is HTTPS to public sites. Add `--user` to run a
  program as an ordinary user of the world and not its root, as a browser
  should be. The kernel has seccomp and Landlock, so Firefox's and
  Ladybird's seccomp sandboxing is on (checked: every helper process runs
  under a filter). User namespaces are off, so the layer of Firefox's
  sandbox that needs them is not. Its GUI programs can reach the screen
  three ways:
  - **A window on Asta's desktop** (`asta-world run NAME --gui -- firefox`).
    The world gets only the display socket. Firefox, Ladybird, Dolphin, foot
    and kitty have been run this way, with their menus. A program that draws
    its own title bar gets no second one from Asta.
  - **A whole desktop in one Asta window** (`asta-world run NAME --gui -- sway`,
    or `cage firefox` for a single app with nothing around it). Still only
    the socket, and it opens filling the screen.
  - **A desktop that owns the screen** (`asta-world session`). That world sees
    every key and can show Asta's own programs, the coding agent's terminal
    included, so it is trusted as much as Asta itself. If it exits three times
    in a row, Asta's own desktop starts in its place.

  ![KDE Plasma from an Alpine world, with Asta's terminal beside Konsole](images/plasma-world.png)

  *KDE Plasma from an Alpine world owning the screen. Asta's terminal is on the
  left and Plasma's Konsole on the right: the same kernel, two systems.*

## The agent and the GUI together

The coding agent and the GUI are on different terminals of the same screen, and
both keep running whichever one you are looking at. The agent is on `tty1`,
the text terminals are `tty1` to `tty6`, and the GUI takes the next free one,
normally `tty7`.

| From | To | Keys |
| --- | --- | --- |
| The GUI | A text terminal | Ctrl+Alt+F1 to F6 |
| A text terminal | Another text terminal | Alt+F1 to F6 |
| A text terminal | The GUI | Alt+F7 |

Your own desktop usually takes Ctrl+Alt+F-keys before the VM sees them. In
virt-manager, use the Send Key menu, which has each of them. Alt+F7 from a
text terminal goes through as it is.

You can work with both in any of these ways:

- **Switch between them.** Ask the agent for something on `tty1`, press Alt+F7
  to see it in the GUI, and Ctrl+Alt+F1 to go back. The agent carries on
  working while you are away, and a window it opens is there when you return.
- **Put the agent in a window.** In the GUI's terminal, or from any shell,
  `asta-term -- claude &` opens the coding agent in its own window beside what
  it is changing. This is a second session of the agent, and the one on `tty1`
  is still there. The GUI's terminal can copy and paste, which the text
  terminals can't.
- **Use the serial console for the agent.** In virt-manager, View > Consoles >
  Serial 1 shows a terminal that waits for Enter and then starts an agent.
  Leave the screen on the GUI and talk to the agent there, with your own
  computer's copy and paste.

A change to the compositor restarts the GUI and closes its windows. When the
agent makes that change from a window inside the GUI, the GUI is left running
and the agent says how to restart it (`asta gui stop; asta gui start`). That
restart closes the agent's own window, so it is best done from `tty1` or the
serial console.

## Changing the system

`/src` is Asta itself, as source in git. `/system.spec` lists what's built and
run. The coding agent changes them, then runs:

```bash
gen build -m "what was asked" && gen switch
```

Only what changed is rebuilt, and the switch is atomic. The new generation is on
probation: its checks run, and you or a second agent session `gen confirm` or
`gen reject` it. A broken one rolls back by itself, `/src` included.

The kernel can change too. The boot image's recipe is in `/src/boot`: the kernel
config, the initramfs list, the root files and the pinned kernel source. This

```bash
gen build --boot -m "what was asked" && asta upgrade --reboot
```

builds the kernel and the trusted core (init, `asta`, `gen`, `svc`) in the VM and
boots them on probation. If the new image doesn't start or isn't kept, the
previous one comes back and so does `/src`. The attempt is kept on the branch
`failed/gen-N`.

Prompt packages: `asta-pkg install PROMPT.md` makes an app from a description.
An agent writes it in a sandbox, root checks it by rule, and a second agent
session approves the exact change. The app always runs as an unprivileged user.

Your own remote: `asta remote set https://github.com/you/my-asta.git` pushes
`/src`, with every change and generation tag, to a repository of yours after
each confirmed generation. `asta remote restore URL` takes that history onto a
fresh install.

## Upgrading

```bash
asta upgrade
```

An installed Asta upgrades in place and keeps everything made on it: files,
settings, the coding agents and the changes to `/src`.

1. It downloads the newest release, `asta-update-vN` on GitHub, and checks its
   signature and every file's hash. It needs no GitHub account or token.
   (`asta upgrade --token` saves one, for a fork that is private.)
2. If the release needs a newer seed, it fetches and checks that too, and
   unpacks it to `/persist/seeds`.
3. It merges the new source into `/src`. Your commits stay. If they conflict,
   it stops, your coding agent resolves the conflicts, and
   `asta upgrade --continue` carries on.
4. It builds and restarts. If this machine changed its own system source, the
   boot image is built here from the merged source, so those changes stay in.

The new version runs on probation. If it doesn't start or its checks fail, the
previous version comes back by itself, on its own seed, with `/src` as it was.
`asta upgrade --status` shows where an upgrade is.

## When it won't start

Asta fixes what it can at boot:

- If the boot image can't be read or won't load, AstaBoot starts the one from
  before the last upgrade.
- If the boot image loads but never comes up, AstaBoot gives it three tries,
  then says so and starts the previous one. A try is spent when the kernel
  starts, and Asta gives the tries back each time it comes up. While the
  previous image is running, every console says so. To go back to the newer
  one, run `asta boot retry` and restart, or press `r` at AstaBoot's prompt.
- If the root filesystem won't mount, init runs `e2fsck` from the seed
  partition, then mounts it.
- If the link to the current generation is missing, Asta goes back to the
  newest confirmed generation.

The live ISO repairs the rest: AstaBoot deleted, no working boot image left, or
a damaged partition table or seed partition. Boot the ISO with the disk
attached:

```bash
asta repair /dev/vda
```

says what it would do, and `asta repair /dev/vda --yes` does it. It restores
both copies of the partition table, AstaBoot, the boot image and the seed
partition, then runs `e2fsck` on the root partition. It never formats the root
partition, so `/persist` keeps whatever `e2fsck` can save.

[Back to the README](../README.md)
