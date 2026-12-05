//! The network configuration, and its text form (IOS-style running-config).
//!
//! The text form is just the configuration commands, so a saved config is
//! applied by running it through the same parser the CLI uses. Wi-Fi
//! passwords never appear in it: they live in a separate root-only file and
//! show as `password ****`.

use std::collections::BTreeMap;
use std::net::Ipv4Addr;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Method {
    Unset,
    Dhcp,
    Static(Ipv4Addr, u8),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Interface {
    pub method: Method,
    pub shutdown: bool,
    pub ssid: Option<String>,
    pub password: Option<String>,
}

impl Default for Interface {
    fn default() -> Self {
        Interface { method: Method::Unset, shutdown: false, ssid: None, password: None }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Config {
    pub interfaces: BTreeMap<String, Interface>,
    pub default_gateway: Option<Ipv4Addr>,
    pub name_servers: Vec<Ipv4Addr>,
}

/// The configuration a fresh Asta starts with: DHCP on the first Ethernet port.
pub fn factory_default() -> Config {
    let mut c = Config::default();
    c.interfaces.insert("eth0".into(), Interface { method: Method::Dhcp, ..Interface::default() });
    c
}

pub fn prefix_to_mask(prefix: u8) -> Ipv4Addr {
    let bits: u32 = if prefix == 0 { 0 } else { u32::MAX.checked_shl(32u32.saturating_sub(u32::from(prefix))).unwrap_or(0) };
    Ipv4Addr::from(bits)
}

/// A netmask as a prefix length; None unless the mask is contiguous ones.
pub fn mask_to_prefix(mask: Ipv4Addr) -> Option<u8> {
    let bits = u32::from(mask);
    let ones = bits.leading_ones();
    if bits.checked_shl(ones).unwrap_or(0) != 0 {
        return None;
    }
    u8::try_from(ones).ok()
}

/// Interface names as the kernel allows them (and nothing that could be a path).
pub fn valid_interface_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 15
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
        && !name.starts_with('.')
}

/// SSIDs are 1 to 32 bytes; we also require printable text with no newline.
pub fn valid_ssid(ssid: &str) -> Result<(), String> {
    if ssid.is_empty() || ssid.len() > 32 || ssid.chars().any(|c| c.is_control()) {
        return Err("an SSID is 1 to 32 bytes of printable text".into());
    }
    Ok(())
}

/// WPA passphrases are 8 to 63 printable ASCII characters. `"` and `\` are
/// refused because wpa_supplicant's config quoting can't carry them safely.
pub fn valid_password(pass: &str) -> Result<(), String> {
    if !(8..=63).contains(&pass.len()) || !pass.bytes().all(|b| (0x20..0x7f).contains(&b)) {
        return Err("a Wi-Fi password is 8 to 63 printable ASCII characters".into());
    }
    if pass.contains('"') || pass.contains('\\') {
        return Err("passwords containing \" or \\ aren't supported yet".into());
    }
    Ok(())
}

impl Config {
    pub fn interface_mut(&mut self, name: &str) -> &mut Interface {
        self.interfaces.entry(name.to_string()).or_default()
    }

    /// The running-config text. `show_secrets`: false masks passwords (for
    /// display), true leaves them out entirely (for saving; see `secrets`).
    pub fn render(&self, mask_passwords: bool) -> String {
        let mut out = String::from("!\n! Asta network configuration\n!\n");
        for (name, iface) in &self.interfaces {
            out.push_str(&format!("interface {}\n", name));
            if let Some(ssid) = &iface.ssid {
                out.push_str(&format!(" ssid {}\n", ssid));
            }
            if iface.password.is_some() && mask_passwords {
                out.push_str(" password ****\n");
            }
            match &iface.method {
                Method::Unset => out.push_str(" no ip address\n"),
                Method::Dhcp => out.push_str(" ip address dhcp\n"),
                Method::Static(addr, prefix) => out.push_str(&format!(" ip address {} {}\n", addr, prefix_to_mask(*prefix))),
            }
            out.push_str(if iface.shutdown { " shutdown\n" } else { " no shutdown\n" });
            out.push_str("!\n");
        }
        if let Some(gw) = self.default_gateway {
            out.push_str(&format!("ip route 0.0.0.0 0.0.0.0 {}\n", gw));
        }
        if !self.name_servers.is_empty() {
            let list: Vec<String> = self.name_servers.iter().map(Ipv4Addr::to_string).collect();
            out.push_str(&format!("ip name-server {}\n", list.join(" ")));
        }
        out.push_str("end\n");
        out
    }

    /// The Wi-Fi passwords, one `INTERFACE PASSWORD` per line (root-only file).
    pub fn secrets(&self) -> String {
        let mut out = String::new();
        for (name, iface) in &self.interfaces {
            if let Some(p) = &iface.password {
                out.push_str(&format!("{} {}\n", name, p));
            }
        }
        out
    }

    pub fn load_secrets(&mut self, text: &str) {
        for line in text.lines().take(64) {
            if let Some((name, pass)) = line.split_once(' ') {
                if valid_interface_name(name) && valid_password(pass).is_ok() {
                    if let Some(iface) = self.interfaces.get_mut(name) {
                        iface.password = Some(pass.to_string());
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_and_prefixes() {
        assert_eq!(prefix_to_mask(24), Ipv4Addr::new(255, 255, 255, 0));
        assert_eq!(prefix_to_mask(0), Ipv4Addr::new(0, 0, 0, 0));
        assert_eq!(prefix_to_mask(32), Ipv4Addr::new(255, 255, 255, 255));
        assert_eq!(mask_to_prefix(Ipv4Addr::new(255, 255, 240, 0)), Some(20));
        assert_eq!(mask_to_prefix(Ipv4Addr::new(255, 0, 255, 0)), None);
    }

    #[test]
    fn passwords_never_reach_the_config_text() {
        let mut c = factory_default();
        let wlan = c.interface_mut("wlan0");
        wlan.ssid = Some("HomeNet".into());
        wlan.password = Some("MySecret1".into());
        assert!(!c.render(true).contains("MySecret1"));
        assert!(c.render(true).contains("password ****"));
        assert!(!c.render(false).contains("password"));
        assert_eq!(c.secrets(), "wlan0 MySecret1\n");
    }

    #[test]
    fn names_and_secrets_are_checked() {
        assert!(valid_interface_name("eth0"));
        assert!(!valid_interface_name("../etc"));
        assert!(!valid_interface_name("a-very-long-interface-name"));
        assert!(valid_password("short").is_err());
        assert!(valid_password("has\"quote").is_err());
        assert!(valid_ssid("").is_err());
        assert!(valid_ssid("line\nbreak").is_err());
    }
}
