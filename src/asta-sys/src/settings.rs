//! Asta's settings: `/persist/asta/settings`, one `key = value` per line.
//!
//! Only known keys with valid values are accepted, on read and on write, so a
//! damaged or edited file can't make init or the console do something odd: a
//! bad line is reported and treated as unset (the console then asks again).

use std::fs;
use std::io::Write;
use std::path::Path;

pub const DIR: &str = "/persist/asta";
pub const FILE: &str = "/persist/asta/settings";
pub const ZONEINFO: &str = "/usr/share/zoneinfo";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Settings {
    /// Should the coding agent run as root? None until the first-boot question is answered.
    /// (The key is still called claude-root, for existing installs.)
    pub claude_root: Option<bool>,
    /// The coding agent the console runs (a name from /etc/asta/agents.conf),
    /// or "shell" for none. None until the first-boot question is answered.
    pub agent: Option<String>,
    /// An IANA time zone name, e.g. "Australia/Sydney".
    pub timezone: Option<String>,
    /// Start the GUI at boot (default: no; Asta boots to the console).
    pub gui: Option<bool>,
    /// The program that owns the screen when the GUI is on.
    pub gui_session: Option<String>,
}

pub const DEFAULT_GUI_SESSION: &str = "/asta/asta-compositor";

/// A GUI session program: runs as root with the screen and input devices,
/// so only from places only root can change: the current generation, the
/// boot image, or a world's session script (made by asta-world, as root).
/// The supervisor also checks ownership again at launch (`check_root_owned`).
pub fn check_program(path: &str) -> Result<(), String> {
    let plain = path.len() <= 200
        && path.chars().all(|c| c.is_ascii_alphanumeric() || "/._-+".contains(c))
        && !path.split('/').any(|p| p == ".." || p == ".");
    let world_session = path
        .strip_prefix("/persist/worlds/")
        .and_then(|rest| rest.strip_suffix("/session"))
        .is_some_and(|name| !name.is_empty() && !name.contains('/'));
    let ok = plain && (path.starts_with("/current/bin/") || path.starts_with("/asta/") || world_session);
    if ok {
        Ok(())
    } else {
        Err(format!("{:?} isn't allowed: use /current/bin/NAME (build it with gen), /asta/NAME, or a world's session (asta-world session)", path))
    }
}

/// True if `path` and every directory above it are owned by root and not
/// writable by group or others (so no other user can swap what runs).
pub fn check_root_owned(path: &str) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    let real = fs::canonicalize(path).map_err(|e| format!("{}: {}", path, e))?;
    let mut p = Some(real.as_path());
    while let Some(dir) = p {
        let m = fs::metadata(dir).map_err(|e| format!("{}: {}", dir.display(), e))?;
        if m.uid() != 0 || m.mode() & 0o022 != 0 {
            return Err(format!("{} isn't root-only (owner {}, mode {:o})", dir.display(), m.uid(), m.mode() & 0o7777));
        }
        p = dir.parent();
    }
    Ok(())
}

pub const KEYS: &[(&str, &str)] = &[
    ("claude-root", "yes or no: whether the coding agent runs as root"),
    ("agent", "the coding agent the console runs (asta agent list), or shell"),
    ("timezone", "an IANA time zone such as Australia/Sydney or UTC"),
    ("gui", "yes or no: start the GUI at boot (asta gui on/off also starts/stops it now)"),
    ("gui-session", "the program that runs the GUI (default /asta/asta-compositor; your own compositor or window manager works too)"),
];

pub fn parse_bool(value: &str) -> Result<bool, String> {
    match value {
        "yes" | "y" | "true" => Ok(true),
        "no" | "n" | "false" => Ok(false),
        _ => Err(format!("{:?} isn't yes or no", value)),
    }
}

/// A time zone name that exists in the seed's zoneinfo, as a plain relative
/// path (no "..", no leading "/"), naming a regular file.
pub fn check_timezone(name: &str) -> Result<(), String> {
    let ok_chars = name.chars().all(|c| c.is_ascii_alphanumeric() || "/_+-".contains(c));
    if name.is_empty() || name.len() > 64 || !ok_chars || name.starts_with('/') || name.split('/').any(|p| p.is_empty() || p == "..")
    {
        return Err(format!("{:?} isn't a time zone name", name));
    }
    match fs::symlink_metadata(Path::new(ZONEINFO).join(name)) {
        Ok(m) if m.is_file() => Ok(()),
        _ => Err(format!("no time zone called {:?} (see {})", name, ZONEINFO)),
    }
}

impl Settings {
    /// Read the settings file. Missing file: all unset. Bad lines are returned
    /// as warnings and left unset.
    pub fn load() -> (Settings, Vec<String>) {
        let text = match fs::read_to_string(FILE) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (Settings::default(), Vec::new()),
            Err(e) => return (Settings::default(), vec![format!("can't read {}: {}", FILE, e)]),
        };
        Settings::parse(&text)
    }

    pub fn parse(text: &str) -> (Settings, Vec<String>) {
        let mut s = Settings::default();
        let mut warnings = Vec::new();
        for line in text.lines().take(100) {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                warnings.push(format!("ignored a line without '=' in {}", FILE));
                continue;
            };
            if let Err(e) = s.set(key.trim(), value.trim()) {
                warnings.push(format!("ignored {}: {}", key.trim(), e));
            }
        }
        (s, warnings)
    }

    /// Set one key from text, validating it.
    pub fn set(&mut self, key: &str, value: &str) -> Result<(), String> {
        match key {
            "claude-root" => self.claude_root = Some(parse_bool(value)?),
            "timezone" => {
                check_timezone(value)?;
                self.timezone = Some(value.to_string());
            }
            "gui" => self.gui = Some(parse_bool(value)?),
            "agent" => {
                let ok = !value.is_empty() && value.len() <= 32 && value.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
                if !ok {
                    return Err(format!("{:?} isn't an agent name (see asta agent list)", value));
                }
                self.agent = Some(value.to_string());
            }
            "gui-session" => {
                check_program(value)?;
                self.gui_session = Some(value.to_string());
            }
            _ => return Err(format!("unknown setting {:?}", key)),
        }
        Ok(())
    }

    pub fn render(&self) -> String {
        let mut out = String::from("# Asta settings. Change them with: asta set KEY VALUE\n");
        if let Some(root) = self.claude_root {
            out.push_str(&format!("claude-root = {}\n", if root { "yes" } else { "no" }));
        }
        if let Some(a) = &self.agent {
            out.push_str(&format!("agent = {}\n", a));
        }
        if let Some(tz) = &self.timezone {
            out.push_str(&format!("timezone = {}\n", tz));
        }
        if let Some(gui) = self.gui {
            out.push_str(&format!("gui = {}\n", if gui { "yes" } else { "no" }));
        }
        if let Some(s) = &self.gui_session {
            out.push_str(&format!("gui-session = {}\n", s));
        }
        out
    }

    /// Write the file atomically (temporary file, then rename), root-only.
    pub fn save(&self) -> Result<(), String> {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        fs::DirBuilder::new().recursive(true).mode(0o700).create(DIR).map_err(|e| format!("{}: {}", DIR, e))?;
        let tmp = format!("{}.new", FILE);
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| format!("{}: {}", tmp, e))?;
        f.write_all(self.render().as_bytes()).map_err(|e| format!("{}: {}", tmp, e))?;
        f.sync_all().map_err(|e| format!("{}: {}", tmp, e))?;
        fs::rename(&tmp, FILE).map_err(|e| format!("{}: {}", FILE, e))
    }
}

/// Point /etc/localtime at the configured zone (UTC when unset).
pub fn apply_timezone(tz: Option<&str>) -> Result<(), String> {
    let target = match tz {
        Some(name) => {
            check_timezone(name)?;
            format!("{}/{}", ZONEINFO, name)
        }
        None => format!("{}/UTC", ZONEINFO),
    };
    let tmp = "/etc/localtime.new";
    let _ = fs::remove_file(tmp);
    std::os::unix::fs::symlink(&target, tmp).map_err(|e| format!("{}: {}", tmp, e))?;
    fs::rename(tmp, "/etc/localtime").map_err(|e| format!("/etc/localtime: {}", e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_keys_parse_and_render() {
        let (s, w) = Settings::parse("# c\nclaude-root = no\n");
        assert!(w.is_empty());
        assert_eq!(s.claude_root, Some(false));
        assert_eq!(s.render(), "# Asta settings. Change them with: asta set KEY VALUE\nclaude-root = no\n");
    }

    #[test]
    fn bad_lines_are_reported_and_left_unset() {
        let (s, w) = Settings::parse("claude-root = maybe\nshell = /bin/evil\nnonsense\n");
        assert_eq!(s, Settings::default());
        assert_eq!(w.len(), 3);
    }

    #[test]
    fn time_zone_names_cannot_escape_zoneinfo() {
        for bad in ["../../etc/passwd", "/etc/passwd", "", "a//b", "Australia/../../x", "a b", "x\0"] {
            assert!(check_timezone(bad).is_err(), "{:?}", bad);
        }
        assert!(check_program("/current/bin/my-wm").is_ok());
        assert!(check_program("/persist/worlds/kde/session").is_ok());
        for bad in ["relative/wm", "/a/../b", "/x;rm", "/x y", "/home/claude/my-wm/target/release/my-wm", "/current/bin/../../tmp/x", "/persist/worlds/a/b/session", "/tmp/wm"] {
            assert!(check_program(bad).is_err(), "{:?}", bad);
        }
    }
}
