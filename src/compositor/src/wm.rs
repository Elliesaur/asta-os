//! Window policy for Asta's reference compositor: where new windows go, how
//! they're framed, and what a click on the frame means. The server
//! (server.rs) does the protocol and asks this module every policy question.
//!
//! To make a different window manager, change this file: for example, give
//! `place` a tiling layout and draw no title bars. Or replace the whole
//! compositor: `asta set gui-session /path/to/yours` (it can reuse asta-sys
//! for the display and input, wayland-wire for the protocol, and gui for text).

use crate::display::Rect;
use crate::render::{self, Canvas, TITLE_H};
use crate::server::Mode;

/// What part of a window the pointer is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    Content,
    TitleBar,
    Close,
    /// The frame's edge or corner, for resizing: xdg_toplevel's edge bits
    /// (`EDGE_TOP` and so on), which the server also accepts from clients.
    Edge(u32),
}

pub const EDGE_TOP: u32 = 1;
pub const EDGE_BOTTOM: u32 = 2;
pub const EDGE_LEFT: u32 = 4;
pub const EDGE_RIGHT: u32 = 8;

/// How far outside the content the edges can be grabbed.
const GRIP: i32 = 6;
/// How far along an edge from a corner still grabs the corner.
const CORNER: i32 = 16;
/// The smallest a window can be resized to.
pub const MIN_SIZE: (i32, i32) = (120, 60);

pub struct Policy {
    cascade: i32,
    /// Title text (None if the font can't be loaded: frames still work).
    font: Option<gui::font::Font>,
}

impl Default for Policy {
    fn default() -> Self {
        let font = gui::font::Font::load(gui::SANS).ok();
        Policy { cascade: 0, font }
    }
}

impl Policy {
    /// Where a new window's content goes: cascading from the top left.
    pub fn place(&mut self, _screen: (u32, u32)) -> (i32, i32) {
        let step = self.cascade;
        self.cascade = self.cascade.saturating_add(1).rem_euclid(8);
        (step.saturating_mul(32).saturating_add(80), step.saturating_mul(32).saturating_add(60 + TITLE_H))
    }

    /// Whether a new window should fill the screen from the start: a
    /// desktop from a world running as one window (sway, labwc and cage call
    /// themselves "wlroots", weston "Weston Compositor").
    pub fn starts_maximized(&self, app_id: &str, title: &str) -> bool {
        app_id == "wlroots" || title.starts_with("wlroots - ") || title.starts_with("Weston Compositor")
    }

    /// Where a window let go of at this pointer position would snap: the
    /// top edge fills the screen, a side edge takes that half.
    pub fn snap(&self, pointer: (i32, i32), screen: (u32, u32)) -> Option<Mode> {
        let (w, _) = (i32::try_from(screen.0).unwrap_or(i32::MAX), screen.1);
        const EDGE: i32 = 3;
        if pointer.0 < EDGE {
            Some(Mode::Left)
        } else if pointer.0 >= w.saturating_sub(EDGE) {
            Some(Mode::Right)
        } else if pointer.1 < EDGE {
            Some(Mode::Maximized)
        } else {
            None
        }
    }

    /// The window's whole area on screen, frame included.
    pub fn bounds(&self, x: i32, y: i32, w: i32, h: i32) -> Rect {
        Rect::new(x.saturating_sub(2), y.saturating_sub(TITLE_H).saturating_sub(2), w.saturating_add(4), h.saturating_add(TITLE_H).saturating_add(4))
    }

    /// Which part of a window (content at x, y, size w x h) a point is on.
    pub fn hit(&self, x: i32, y: i32, w: i32, h: i32, px: i32, py: i32) -> Option<Part> {
        let inside_x = px >= x && px < x.saturating_add(w);
        if inside_x && py >= y && py < y.saturating_add(h) {
            return Some(Part::Content);
        }
        if inside_x && py >= y.saturating_sub(TITLE_H) && py < y {
            let (bx, by) = render::close_button(x, y, w);
            let on_close = px >= bx && px < bx.saturating_add(18) && py >= by && py < by.saturating_add(18);
            return Some(if on_close { Part::Close } else { Part::TitleBar });
        }
        // The edges: a band GRIP wide around the frame, title bar included.
        let (left, right) = (x.saturating_sub(GRIP), x.saturating_add(w).saturating_add(GRIP));
        let (top, bottom) = (y.saturating_sub(TITLE_H).saturating_sub(GRIP), y.saturating_add(h).saturating_add(GRIP));
        if px < left || px >= right || py < top || py >= bottom {
            return None;
        }
        let mut edges = 0;
        if px < x || px < left.saturating_add(CORNER) && (py < y.saturating_sub(TITLE_H) || py >= y.saturating_add(h)) {
            edges |= EDGE_LEFT;
        }
        if px >= x.saturating_add(w) || px >= right.saturating_sub(CORNER) && (py < y.saturating_sub(TITLE_H) || py >= y.saturating_add(h)) {
            edges |= EDGE_RIGHT;
        }
        if py < y.saturating_sub(TITLE_H) || py < top.saturating_add(CORNER) && (px < x || px >= x.saturating_add(w)) {
            edges |= EDGE_TOP;
        }
        if py >= y.saturating_add(h) || py >= bottom.saturating_sub(CORNER) && (px < x || px >= x.saturating_add(w)) {
            edges |= EDGE_BOTTOM;
        }
        (edges != 0).then_some(Part::Edge(edges))
    }

    /// A window's new content rectangle while its `edges` are dragged by
    /// (dx, dy) from `start` (x, y, w, h): the opposite edges stay put.
    /// `min` and `max` are the client's limits (0: none); `screen` caps it.
    #[allow(clippy::too_many_arguments, reason = "a rectangle, the drag, and the limits it must respect")]
    pub fn resize(&self, start: (i32, i32, i32, i32), edges: u32, dx: i32, dy: i32, min: (i32, i32), max: (i32, i32), screen: (i32, i32)) -> (i32, i32, i32, i32) {
        let (x, y, w, h) = start;
        let fit = |v: i32, lo: i32, hi: i32, room: i32| {
            let hi = if hi > 0 { hi } else { i32::MAX };
            let lo = lo.max(0);
            v.min(hi).min(room).max(lo).max(1)
        };
        let nw = match (edges & EDGE_LEFT != 0, edges & EDGE_RIGHT != 0) {
            (true, false) => w.saturating_sub(dx),
            (false, true) => w.saturating_add(dx),
            _ => w,
        };
        let nh = match (edges & EDGE_TOP != 0, edges & EDGE_BOTTOM != 0) {
            (true, false) => h.saturating_sub(dy),
            (false, true) => h.saturating_add(dy),
            _ => h,
        };
        let nw = fit(nw, min.0.max(MIN_SIZE.0), max.0, screen.0);
        let nh = fit(nh, min.1.max(MIN_SIZE.1), max.1, screen.1.saturating_sub(TITLE_H));
        let nx = if edges & EDGE_LEFT != 0 { x.saturating_add(w).saturating_sub(nw) } else { x };
        let ny = if edges & EDGE_TOP != 0 { y.saturating_add(h).saturating_sub(nh).max(TITLE_H) } else { y };
        (nx, ny, nw, nh)
    }

    #[allow(clippy::too_many_arguments, reason = "a frame is a window rectangle plus focus, title and clip")]
    pub fn draw_frame(&self, canvas: &mut Canvas, x: i32, y: i32, w: i32, h: i32, focused: bool, title: &str, clip: Rect) {
        canvas.frame(x, y, w, h, focused, clip);
        let Some(font) = &self.font else { return };
        const SIZE: f32 = 14.0;
        // Titles stop short of the close button.
        let room = f64::from(w.saturating_sub(40));
        let mut pen = f64::from(x.saturating_add(10));
        let baseline = y.saturating_sub(TITLE_H / 2).saturating_add(5);
        for c in title.chars() {
            let id = font.glyph_index(c);
            let adv = f64::from(font.advance(id, SIZE));
            if pen + adv - f64::from(x) > room {
                break;
            }
            let b = font.render(id, SIZE, 0.0);
            #[allow(clippy::cast_possible_truncation, reason = "a screen coordinate")]
            canvas.glyph(&b, pen.round() as i32, baseline, 0xffff_ffff, clip);
            pen += adv;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> Policy {
        Policy { cascade: 0, font: None }
    }

    #[test]
    fn snapping_at_the_screen_edges() {
        let p = policy();
        let at = |x, y| p.snap((x, y), (1280, 800));
        assert_eq!(at(0, 300), Some(Mode::Left));
        assert_eq!(at(1279, 300), Some(Mode::Right));
        assert_eq!(at(640, 0), Some(Mode::Maximized));
        assert_eq!(at(0, 0), Some(Mode::Left));
        assert_eq!(at(640, 300), None);
    }

    #[test]
    fn edges_and_corners() {
        let p = policy();
        // Content at (100, 100), 200 x 100: the frame's title bar is above it.
        let hit = |px, py| p.hit(100, 100, 200, 100, px, py);
        assert_eq!(hit(150, 150), Some(Part::Content));
        assert_eq!(hit(150, 90), Some(Part::TitleBar));
        assert_eq!(hit(97, 150), Some(Part::Edge(EDGE_LEFT)));
        assert_eq!(hit(303, 150), Some(Part::Edge(EDGE_RIGHT)));
        assert_eq!(hit(150, 203), Some(Part::Edge(EDGE_BOTTOM)));
        assert_eq!(hit(150, 100 - TITLE_H - 3), Some(Part::Edge(EDGE_TOP)));
        assert_eq!(hit(303, 203), Some(Part::Edge(EDGE_RIGHT | EDGE_BOTTOM)));
        assert_eq!(hit(97, 100 - TITLE_H - 3), Some(Part::Edge(EDGE_LEFT | EDGE_TOP)));
        assert_eq!(hit(310, 150), None);
    }

    #[test]
    fn resize_keeps_the_opposite_edge() {
        let p = policy();
        let start = (100, 100, 200, 100);
        assert_eq!(p.resize(start, EDGE_RIGHT | EDGE_BOTTOM, 50, 30, (0, 0), (0, 0), (1280, 800)), (100, 100, 250, 130));
        assert_eq!(p.resize(start, EDGE_LEFT, 20, 0, (0, 0), (0, 0), (1280, 800)), (120, 100, 180, 100));
        // Never below the minimum, never above the client's maximum.
        assert_eq!(p.resize(start, EDGE_LEFT, 500, 0, (0, 0), (0, 0), (1280, 800)), (180, 100, MIN_SIZE.0, 100));
        assert_eq!(p.resize(start, EDGE_RIGHT, 500, 0, (0, 0), (300, 0), (1280, 800)), (100, 100, 300, 100));
    }
}
