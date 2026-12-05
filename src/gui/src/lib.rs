//! Asta's toolkit.
//!
//! - `font`: TrueType parsing and anti-aliased glyph rendering.
//! - `draw`: an ARGB image with rectangles and text (glyphs cached).
//! - `window`: a Wayland window (xdg_shell) with double-buffered shared memory.
//! - `keys`: evdev key codes to characters (US layout).
//! - `app`: the Elm-style loop: state, `view` builds widgets, events become
//!   messages, `update` changes the state.

pub mod app;
pub mod draw;
pub mod font;
pub mod keys;
pub mod window;

pub const SANS: &str = "/usr/share/fonts/dejavu/DejaVuSans.ttf";
pub const MONO: &str = "/usr/share/fonts/dejavu/DejaVuSansMono.ttf";
pub const MONO_BOLD: &str = "/usr/share/fonts/dejavu/DejaVuSansMono-Bold.ttf";
