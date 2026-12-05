//! evdev key codes to characters, US layout. (No XKB: Asta's compositor
//! sends raw key codes and Asta's apps map them here.)

pub const ESC: u32 = 1;
pub const BACKSPACE: u32 = 14;
pub const TAB: u32 = 15;
pub const ENTER: u32 = 28;
pub const LEFT_CTRL: u32 = 29;
pub const LEFT_SHIFT: u32 = 42;
pub const RIGHT_SHIFT: u32 = 54;
pub const LEFT_ALT: u32 = 56;
pub const CAPS_LOCK: u32 = 58;
pub const KP_ENTER: u32 = 96;
pub const RIGHT_CTRL: u32 = 97;
pub const RIGHT_ALT: u32 = 100;
pub const HOME: u32 = 102;
pub const UP: u32 = 103;
pub const PAGE_UP: u32 = 104;
pub const LEFT: u32 = 105;
pub const RIGHT: u32 = 106;
pub const END: u32 = 107;
pub const DOWN: u32 = 108;
pub const PAGE_DOWN: u32 = 109;
pub const INSERT: u32 = 110;
pub const DELETE: u32 = 111;

/// The character a key makes, if any.
pub fn char_for(code: u32, shift: bool) -> Option<char> {
    const ROWS: &[(u32, &str, &str)] = &[
        (2, "1234567890-=", "!@#$%^&*()_+"),
        (16, "qwertyuiop[]", "QWERTYUIOP{}"),
        (30, "asdfghjkl;'`", "ASDFGHJKL:\"~"),
        (43, "\\zxcvbnm,./", "|ZXCVBNM<>?"),
    ];
    if code == 57 {
        return Some(' ');
    }
    // Keypad digits and operators.
    let keypad = match code {
        71 => Some('7'),
        72 => Some('8'),
        73 => Some('9'),
        75 => Some('4'),
        76 => Some('5'),
        77 => Some('6'),
        79 => Some('1'),
        80 => Some('2'),
        81 => Some('3'),
        82 => Some('0'),
        83 => Some('.'),
        55 => Some('*'),
        74 => Some('-'),
        78 => Some('+'),
        98 => Some('/'),
        _ => None,
    };
    if keypad.is_some() {
        return keypad;
    }
    for (first, plain, shifted) in ROWS {
        if let Some(i) = code.checked_sub(*first) {
            let row = if shift { shifted } else { plain };
            if let Some(c) = row.chars().nth(usize::try_from(i).unwrap_or(usize::MAX)) {
                return Some(c);
            }
        }
    }
    None
}

/// Modifier keys held down.
#[derive(Clone, Copy, Debug, Default)]
pub struct Mods {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
}

impl Mods {
    /// Track a key press or release; true if it was a modifier.
    pub fn update(&mut self, code: u32, pressed: bool) -> bool {
        match code {
            LEFT_SHIFT | RIGHT_SHIFT => self.shift = pressed,
            LEFT_CTRL | RIGHT_CTRL => self.ctrl = pressed,
            LEFT_ALT | RIGHT_ALT => self.alt = pressed,
            _ => return false,
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn us_layout() {
        assert_eq!(char_for(30, false), Some('a'));
        assert_eq!(char_for(30, true), Some('A'));
        assert_eq!(char_for(2, true), Some('!'));
        assert_eq!(char_for(13, false), Some('='));
        assert_eq!(char_for(78, false), Some('+'));
        assert_eq!(char_for(57, false), Some(' '));
        assert_eq!(char_for(28, false), None);
        assert_eq!(char_for(9999, false), None);
    }
}
