---
name: new-gui-app
description: Make a graphical app for Asta's Wayland desktop using the gui toolkit (Elm-style). Use when asked for an app with a window.
---

# A new GUI app

The GUI is off until asked for: `asta gui start` (now) or `asta gui on` (also at boot). Apps connect to `/run/wayland/wayland-0` (`WAYLAND_DISPLAY=wayland-0`).

1. Make a component in `/src/apps/<name>` (see new-cli-tool) depending on `gui = { path = "../../gui" }`.
2. Implement `gui::app::App`: `title`, `view` (a `Widget` tree: `Column`/`Row` of `(weight, widget)`, `Button`, `Display`, `Label`), `update(msg)`, `key(char, code, mods)` and `state()` (a text summary used by tests). Run it with `gui::app::run(app, "app-id", width, height)`.
3. For custom drawing (like a terminal), use `gui::window::Window` (events: keys, pointer, frames) with `gui::draw::Image` and `gui::draw::Text` (TrueType, `gui::SANS`, `gui::MONO`).
4. Missing a widget? Add it to `/src/gui/src/app.rs` and rebuild every app that uses it (gen rebuilds them automatically, since they depend on gui).
5. Test it: start it with `ASTA_APP_STATE=/tmp/x.state` and read that file; key codes are evdev codes (`gui::keys`).

Look at `/src/apps/calc` (Elm-style) and `/src/apps/term` (custom drawing) first.
