---
name: window-manager
description: Change how windows behave (tiling, placement, decorations, focus) or replace Asta's compositor with another one. Use when asked for a different window manager or desktop.
---

# Your own window manager

Two levels:

**Change the policy** of Asta's compositor: `/src/compositor/src/wm.rs` decides where windows go (`place`), their frame (`bounds`, `draw_frame`) and what clicks on the frame mean (`hit`). A tiling layout is a change to `place` (and resizing clients through `xdg_toplevel.configure` in `server.rs`). Build, switch, and the GUI restarts with it.

**Replace the compositor**: write a new component that owns the screen, then `asta set gui-session /current/bin/<yours>` and `asta gui stop; asta gui start`. Reuse:
- `asta_sys::drm`: find the display, dumb buffers, mode setting, dirty rectangles; `asta_sys::poll`; evdev input via `/dev/input/event*` (see `/src/compositor/src/input.rs`).
- `wayland-wire`: the Wayland wire format with fd passing.
- `gui`: fonts and drawing.
- `/src/compositor/src/vt.rs`: take a VT of your own the way every Linux desktop does (`asta_sys::vt_free`, `vt_switch`, `kd_set_mode(KD_GRAPHICS)`, `kd_set_keyboard(K_OFF)`), handle Ctrl+Alt+Fn yourself, and drop DRM master (`asta_sys::drm_master`) before switching away. Without K_OFF your keystrokes also land in the text terminal behind the GUI, where Enter starts an agent session.
- The clipboard: `server.rs` holds the selection (`wl_data_device_manager`); `spice.rs` shares it with the host. A replacement compositor that drops these loses copy and paste with the host; `asta clip copy|paste` tests it from a shell.
`/src/compositor` is the reference to read first (server.rs is the protocol).

The GUI supervisor (`asta gui-supervisor`) puts a VT left in graphics mode back to text if your compositor crashes, so a crash never leaves a dead screen. Test with `asta gui start`, then Ctrl+Alt+F1 and Alt+F7 (or whichever VT it took).

Anything that speaks Wayland works, including a compositor from a world (for example KDE's KWin from an Alpine world) given the DRM and input devices.
