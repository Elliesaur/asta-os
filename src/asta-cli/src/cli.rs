//! The command language: modes, a grammar of command patterns, IOS-style
//! matching (any unique prefix of a keyword), `?` help, Tab completion, and
//! the executor.
//!
//! Configuration commands change the running configuration and are applied
//! at once. Leaving configuration mode starts the revert check: if the
//! network doesn't come up as configured before the timer ends, the previous
//! settings come back; if it does, the change is saved as the startup config.

use crate::model::{self, Config, Method};
use crate::net;
use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

pub const STARTUP: &str = "/persist/asta/network.conf";
pub const STARTUP_SECRETS: &str = "/persist/asta/network.secrets";
pub const RUNNING: &str = "/run/asta/network.conf";
pub const RUNNING_SECRETS: &str = "/run/asta/network.secrets";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Exec,
    Priv,
    Config,
    Iface,
}

#[derive(Clone, Copy, Debug)]
enum Tok {
    Kw(&'static str, &'static str),
    Ip(&'static str),
    Mask(&'static str),
    Cidr(&'static str),
    Word(&'static str),
    Rest(&'static str),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Cmd {
    ShowIpIntBrief,
    ShowIpRoute,
    ShowRun,
    ShowStart,
    ShowWlanScan,
    ShowVersion,
    ShowGenerations,
    Ping,
    Enable,
    Disable,
    ConfT,
    WriteMem,
    CopyRunStart,
    Reload,
    Rollback,
    Exit,
    End,
    Interface,
    IpRoute,
    NoIpRoute,
    NameServer,
    NoNameServer,
    Do,
    AddrStatic,
    AddrCidr,
    AddrDhcp,
    NoAddr,
    Shutdown,
    NoShutdown,
    Ssid,
    NoSsid,
    Password,
    NoPassword,
}

struct Pattern {
    modes: &'static [Mode],
    toks: &'static [Tok],
    cmd: Cmd,
}

use Mode::{Config as C, Exec as E, Iface as I, Priv as P};
use Tok::{Cidr, Ip, Kw, Mask, Rest, Word};

const SHOW: Tok = Kw("show", "Show the network and system");
const IP_SHOW: Tok = Kw("ip", "IP information");
const NO: Tok = Kw("no", "Undo a setting");
const IP: Tok = Kw("ip", "IP settings");

const PATTERNS: &[Pattern] = &[
    Pattern { modes: &[E, P], toks: &[SHOW, IP_SHOW, Kw("interface", "IP interface status"), Kw("brief", "One line per interface")], cmd: Cmd::ShowIpIntBrief },
    Pattern { modes: &[E, P], toks: &[SHOW, IP_SHOW, Kw("route", "The routing table")], cmd: Cmd::ShowIpRoute },
    Pattern { modes: &[E, P], toks: &[SHOW, Kw("running-config", "The settings in use now")], cmd: Cmd::ShowRun },
    Pattern { modes: &[E, P], toks: &[SHOW, Kw("startup-config", "The settings used at boot")], cmd: Cmd::ShowStart },
    Pattern { modes: &[E, P], toks: &[SHOW, Kw("wlan", "Wi-Fi"), Kw("scan", "Nearby Wi-Fi networks")], cmd: Cmd::ShowWlanScan },
    Pattern { modes: &[E, P], toks: &[SHOW, Kw("version", "Asta and kernel versions")], cmd: Cmd::ShowVersion },
    Pattern { modes: &[E, P], toks: &[SHOW, Kw("generations", "Recent system generations")], cmd: Cmd::ShowGenerations },
    Pattern { modes: &[E, P], toks: &[Kw("ping", "Send echo requests"), Ip("A.B.C.D  address to ping")], cmd: Cmd::Ping },
    Pattern { modes: &[E], toks: &[Kw("enable", "Privileged commands (needs root)")], cmd: Cmd::Enable },
    Pattern { modes: &[P], toks: &[Kw("disable", "Back to unprivileged commands")], cmd: Cmd::Disable },
    Pattern { modes: &[P], toks: &[Kw("configure", "Enter configuration mode"), Kw("terminal", "Configure from this terminal")], cmd: Cmd::ConfT },
    Pattern { modes: &[P], toks: &[Kw("write", "Save the running config"), Kw("memory", "As the startup config")], cmd: Cmd::WriteMem },
    Pattern { modes: &[P], toks: &[Kw("write", "Save the running config")], cmd: Cmd::WriteMem },
    Pattern { modes: &[P], toks: &[Kw("copy", "Copy a configuration"), Kw("running-config", "From the running config"), Kw("startup-config", "To the startup config")], cmd: Cmd::CopyRunStart },
    Pattern { modes: &[P], toks: &[Kw("reload", "Restart the machine")], cmd: Cmd::Reload },
    Pattern { modes: &[P], toks: &[Kw("rollback", "Go back to the saved network settings")], cmd: Cmd::Rollback },
    Pattern { modes: &[E, P], toks: &[Kw("exit", "Leave asta-cli")], cmd: Cmd::Exit },
    Pattern { modes: &[E, P], toks: &[Kw("quit", "Leave asta-cli")], cmd: Cmd::Exit },
    Pattern { modes: &[C, I], toks: &[Kw("exit", "Up one level")], cmd: Cmd::Exit },
    Pattern { modes: &[C, I], toks: &[Kw("end", "Back to privileged mode")], cmd: Cmd::End },
    Pattern { modes: &[C, I], toks: &[Kw("interface", "Configure an interface"), Word("NAME  e.g. eth0, wlan0")], cmd: Cmd::Interface },
    Pattern { modes: &[C, I], toks: &[IP, Kw("route", "Static route"), Ip("A.B.C.D  destination (0.0.0.0 for the default route)"), Mask("A.B.C.D  mask"), Ip("A.B.C.D  gateway")], cmd: Cmd::IpRoute },
    Pattern { modes: &[C, I], toks: &[NO, IP, Kw("route", "Static route"), Ip("A.B.C.D  destination"), Mask("A.B.C.D  mask"), Ip("A.B.C.D  gateway")], cmd: Cmd::NoIpRoute },
    Pattern { modes: &[C, I], toks: &[IP, Kw("name-server", "DNS servers"), Rest("A.B.C.D ...  up to three servers")], cmd: Cmd::NameServer },
    Pattern { modes: &[C, I], toks: &[NO, IP, Kw("name-server", "DNS servers")], cmd: Cmd::NoNameServer },
    Pattern { modes: &[C, I], toks: &[Kw("do", "Run a privileged command"), Rest("COMMAND")], cmd: Cmd::Do },
    Pattern { modes: &[I], toks: &[IP, Kw("address", "Interface address"), Ip("A.B.C.D  address"), Mask("A.B.C.D  netmask")], cmd: Cmd::AddrStatic },
    Pattern { modes: &[I], toks: &[IP, Kw("address", "Interface address"), Cidr("A.B.C.D/NN  address and prefix length")], cmd: Cmd::AddrCidr },
    Pattern { modes: &[I], toks: &[IP, Kw("address", "Interface address"), Kw("dhcp", "Get an address by DHCP")], cmd: Cmd::AddrDhcp },
    Pattern { modes: &[I], toks: &[NO, IP, Kw("address", "Interface address")], cmd: Cmd::NoAddr },
    Pattern { modes: &[I], toks: &[Kw("shutdown", "Take the interface down")], cmd: Cmd::Shutdown },
    Pattern { modes: &[I], toks: &[NO, Kw("shutdown", "Bring the interface up")], cmd: Cmd::NoShutdown },
    Pattern { modes: &[I], toks: &[Kw("ssid", "Wi-Fi network name"), Rest("NAME")], cmd: Cmd::Ssid },
    Pattern { modes: &[I], toks: &[NO, Kw("ssid", "Wi-Fi network name")], cmd: Cmd::NoSsid },
    Pattern { modes: &[I], toks: &[Kw("password", "Wi-Fi password (WPA2/WPA3)"), Rest("PASSWORD")], cmd: Cmd::Password },
    Pattern { modes: &[I], toks: &[NO, Kw("password", "Wi-Fi password")], cmd: Cmd::NoPassword },
];

fn parse_ip(s: &str) -> Option<Ipv4Addr> {
    // Exactly four decimal parts; std's parser already refuses leading zeros.
    s.parse().ok()
}

fn accepts(tok: Tok, word: &str) -> bool {
    match tok {
        Kw(..) => false,
        Ip(_) => parse_ip(word).is_some(),
        Mask(_) => parse_ip(word).and_then(model::mask_to_prefix).is_some(),
        Cidr(_) => parse_cidr(word).is_some(),
        Word(_) => !word.is_empty(),
        Rest(_) => true,
    }
}

pub fn parse_cidr(s: &str) -> Option<(Ipv4Addr, u8)> {
    let (ip, len) = s.split_once('/')?;
    let len: u8 = len.parse().ok()?;
    (len <= 32).then_some((parse_ip(ip)?, len))
}

/// Words with their byte offsets in the line.
fn words(line: &str) -> Vec<(usize, &str)> {
    let mut out = Vec::new();
    let mut start = None;
    for (i, c) in line.char_indices() {
        match (c.is_whitespace(), start) {
            (true, Some(s)) => {
                out.push((s, line.get(s..i).unwrap_or("")));
                start = None;
            }
            (false, None) => start = Some(i),
            _ => {}
        }
    }
    if let Some(s) = start {
        out.push((s, line.get(s..).unwrap_or("")));
    }
    out
}

pub enum ParseError {
    Invalid(usize),
    Ambiguous(String),
    Incomplete,
}

/// The patterns still possible after `tokens`, and whether a Rest argument
/// swallowed the end of the line.
fn narrow(mode: Mode, tokens: &[(usize, &str)]) -> Result<Vec<(&'static Pattern, bool)>, ParseError> {
    let mut cands: Vec<(&'static Pattern, bool)> = PATTERNS.iter().filter(|p| p.modes.contains(&mode)).map(|p| (p, false)).collect();
    for (i, (pos, word)) in tokens.iter().enumerate() {
        let lower = word.to_ascii_lowercase();
        let mut next = Vec::new();
        // Keywords: a unique prefix picks one; an exact match always wins.
        let kws: Vec<&'static str> = cands
            .iter()
            .filter(|(_, done)| !done)
            .filter_map(|(p, _)| match p.toks.get(i) {
                Some(Kw(k, _)) if k.starts_with(&lower) => Some(*k),
                _ => None,
            })
            .collect();
        let chosen: Option<&str> = if kws.contains(&lower.as_str()) {
            Some(lower.as_str())
        } else {
            let mut distinct = kws.clone();
            distinct.sort_unstable();
            distinct.dedup();
            if distinct.len() > 1 {
                return Err(ParseError::Ambiguous(word.to_string()));
            }
            distinct.first().copied()
        };
        for (p, done) in &cands {
            if *done {
                next.push((*p, true));
                continue;
            }
            match p.toks.get(i) {
                Some(Kw(k, _)) if Some(*k) == chosen => next.push((*p, false)),
                Some(Rest(_)) => next.push((*p, true)),
                Some(t) if chosen.is_none() && accepts(*t, word) => next.push((*p, false)),
                _ => {}
            }
        }
        if next.is_empty() {
            return Err(ParseError::Invalid(*pos));
        }
        cands = next;
    }
    Ok(cands)
}

/// Parse a line into a command and its arguments (keywords dropped; a Rest
/// argument is the rest of the line as typed).
pub fn parse(mode: Mode, line: &str) -> Result<(Cmd, Vec<String>), ParseError> {
    let tokens = words(line);
    let cands = narrow(mode, &tokens)?;
    let n = tokens.len();
    let done = cands.iter().find(|(p, rest)| *rest || p.toks.len() == n).ok_or(ParseError::Incomplete)?;
    let (pattern, _) = *done;
    let mut args = Vec::new();
    for (i, (pos, word)) in tokens.iter().enumerate() {
        match pattern.toks.get(i) {
            Some(Kw(..)) | None => {}
            Some(Rest(_)) => {
                args.push(line.get(*pos..).unwrap_or("").trim_end().to_string());
                break;
            }
            Some(_) => args.push(word.to_string()),
        }
    }
    Ok((pattern.cmd, args))
}

fn describe(tok: Tok) -> (String, &'static str) {
    match tok {
        Kw(k, h) => (k.to_string(), h),
        Ip(h) | Mask(h) | Cidr(h) | Word(h) | Rest(h) => {
            let (name, help) = h.split_once("  ").unwrap_or((h, ""));
            (name.to_string(), help)
        }
    }
}

/// What `?` shows for a partly typed line.
pub fn help(mode: Mode, line: &str) -> Vec<(String, String)> {
    let tokens = words(line);
    let partial = !line.is_empty() && !line.ends_with(char::is_whitespace);
    let (done, last) = match (partial, tokens.split_last()) {
        (true, Some((last, rest))) => (rest.to_vec(), Some(last.1.to_ascii_lowercase())),
        _ => (tokens.clone(), None),
    };
    let Ok(cands) = narrow(mode, &done) else { return Vec::new() };
    let i = done.len();
    let mut out: Vec<(String, String)> = Vec::new();
    for (p, rest) in &cands {
        if *rest {
            continue;
        }
        match (p.toks.get(i), &last) {
            (Some(Kw(k, h)), Some(prefix)) if k.starts_with(prefix.as_str()) => out.push((k.to_string(), h.to_string())),
            (Some(t), None) => {
                let (n, h) = describe(*t);
                out.push((n, h.to_string()));
            }
            (None, None) => out.push(("<cr>".into(), String::new())),
            _ => {}
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Tab: complete the last word if exactly one keyword fits.
pub fn complete(mode: Mode, line: &str) -> Option<String> {
    if line.is_empty() || line.ends_with(char::is_whitespace) {
        return None;
    }
    let options: Vec<String> = help(mode, line).into_iter().map(|(k, _)| k).filter(|k| !k.contains('.') && k != "<cr>" && k.chars().all(|c| c.is_ascii_lowercase() || c == '-')).collect();
    match options.as_slice() {
        [only] => {
            let start = line.rfind(char::is_whitespace).map(|i| i.saturating_add(1)).unwrap_or(0);
            Some(format!("{}{} ", line.get(..start).unwrap_or(""), only))
        }
        _ => None,
    }
}

// ------------------------------------------------------------------ the session

pub struct Session {
    pub mode: Mode,
    pub iface: String,
    pub running: Config,
    /// The configuration when config mode was entered (for the revert check).
    entered: Option<Config>,
    /// Apply changes to the system (false: only build a configuration).
    pub live: bool,
    pub root: bool,
    pub revert: Duration,
    pub quit: bool,
}

/// Load a configuration from its text form (and, if given, its secrets).
pub fn load_text(text: &str, secrets: Option<&str>) -> Result<Config, String> {
    let mut s = Session::offline(Config::default());
    s.mode = Mode::Config;
    for (n, line) in text.lines().enumerate().take(1000) {
        let line = line.trim();
        if line.is_empty() || line.starts_with('!') || line == "end" {
            continue;
        }
        s.execute(line).map_err(|e| format!("line {}: {}", n.saturating_add(1), e))?;
        if s.mode != Mode::Config && s.mode != Mode::Iface {
            s.mode = Mode::Config;
        }
    }
    if let Some(sec) = secrets {
        s.running.load_secrets(sec);
    }
    Ok(s.running)
}

fn read_opt(path: &str) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

pub fn load_startup() -> Result<Config, String> {
    match read_opt(STARTUP) {
        Some(text) => load_text(&text, read_opt(STARTUP_SECRETS).as_deref()),
        None => Ok(model::factory_default()),
    }
}

pub fn load_running() -> Result<Config, String> {
    match read_opt(RUNNING) {
        Some(text) => load_text(&text, read_opt(RUNNING_SECRETS).as_deref()),
        None => load_startup(),
    }
}

pub fn save(cfg: &Config, path: &str, secrets_path: &str) -> Result<(), String> {
    if let Some(dir) = std::path::Path::new(path).parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {}", dir.display(), e))?;
    }
    net::write_atomic(secrets_path, &cfg.secrets(), 0o600)?;
    net::write_atomic(path, &cfg.render(false), 0o600)
}

impl Session {
    pub fn offline(cfg: Config) -> Session {
        Session { mode: Mode::Exec, iface: String::new(), running: cfg, entered: None, live: false, root: true, revert: Duration::from_secs(45), quit: false }
    }

    pub fn prompt(&self) -> String {
        match self.mode {
            Mode::Exec => "asta> ".into(),
            Mode::Priv => "asta# ".into(),
            Mode::Config => "asta(config)# ".into(),
            Mode::Iface => "asta(config-if)# ".into(),
        }
    }

    /// Run one line. Errors are messages for the user ("% ...").
    pub fn execute(&mut self, line: &str) -> Result<(), String> {
        let line = line.trim();
        if line.is_empty() || line.starts_with('!') {
            return Ok(());
        }
        // `?` at the end of a line: help for what's typed so far, as in IOS.
        if let Some(typed) = line.strip_suffix('?') {
            let options = help(self.mode, typed);
            if options.is_empty() {
                return Err("% Unrecognized command".into());
            }
            for (k, h) in options {
                println!("  {:<18} {}", k, h);
            }
            return Ok(());
        }
        let (cmd, args) = parse(self.mode, line).map_err(|e| match e {
            ParseError::Invalid(pos) => format!("% Invalid input detected at '^' marker.\n{}^", " ".repeat(pos.saturating_add(self.prompt().len()))),
            ParseError::Ambiguous(w) => format!("% Ambiguous command: \"{}\"", w),
            ParseError::Incomplete => "% Incomplete command.".to_string(),
        })?;
        let arg = |i: usize| args.get(i).map(String::as_str).unwrap_or("");
        let before = self.running.clone();
        match cmd {
            Cmd::ShowIpIntBrief => show_ip_int_brief(&self.running),
            Cmd::ShowIpRoute => show_ip_route(),
            Cmd::ShowRun => print!("{}", self.running.render(true)),
            Cmd::ShowStart => match read_opt(STARTUP) {
                Some(t) => print!("{}", load_text(&t, read_opt(STARTUP_SECRETS).as_deref()).map(|c| c.render(true)).unwrap_or(t)),
                None => println!("! No saved configuration yet: the factory default is\n{}", model::factory_default().render(true)),
            },
            Cmd::ShowWlanScan => show_wlan_scan()?,
            Cmd::ShowVersion => show_version(),
            Cmd::ShowGenerations => {
                // `gen` keeps the generations; this shows its log.
                if !std::process::Command::new("/current/bin/gen").arg("log").status().is_ok_and(|s| s.success()) {
                    println!("% Couldn't list the generations (run `gen log` in a shell)");
                }
            }
            Cmd::Ping => crate::ping::ping(parse_ip(arg(0)).ok_or("% Bad address")?)?,
            Cmd::Enable => {
                if !self.root {
                    return Err("% enable needs root: run asta-cli as root".into());
                }
                self.mode = Mode::Priv;
            }
            Cmd::Disable => self.mode = Mode::Exec,
            Cmd::ConfT => {
                self.entered = Some(self.running.clone());
                self.mode = Mode::Config;
                if self.live {
                    println!("Enter configuration commands, one per line. End with end or Ctrl-Z.");
                }
            }
            Cmd::WriteMem | Cmd::CopyRunStart => {
                save(&self.running, STARTUP, STARTUP_SECRETS)?;
                println!("[OK]");
            }
            Cmd::Reload => {
                println!("Restarting...");
                asta_sys::sync();
                let e = asta_sys::reboot(asta_sys::RESTART);
                return Err(format!("% Restart refused: {}", e));
            }
            Cmd::Rollback => {
                let saved = load_startup()?;
                self.set_running(saved);
                println!("Restored the saved network settings.");
            }
            Cmd::Exit => match self.mode {
                Mode::Iface => self.mode = Mode::Config,
                Mode::Config => self.leave_config(),
                _ => self.quit = true,
            },
            Cmd::End => self.leave_config(),
            Cmd::Do => {
                let saved = self.mode;
                self.mode = Mode::Priv;
                let r = self.execute(arg(0));
                self.mode = saved;
                r?;
            }
            Cmd::Interface => {
                if !model::valid_interface_name(arg(0)) {
                    return Err("% Bad interface name".into());
                }
                self.iface = arg(0).to_string();
                self.running.interface_mut(arg(0));
                self.mode = Mode::Iface;
            }
            Cmd::IpRoute | Cmd::NoIpRoute => {
                let (dst, mask, gw) = (parse_ip(arg(0)), parse_ip(arg(1)), parse_ip(arg(2)));
                if dst != Some(Ipv4Addr::UNSPECIFIED) || mask != Some(Ipv4Addr::UNSPECIFIED) {
                    return Err("% Only the default route (0.0.0.0 0.0.0.0 GATEWAY) is supported for now".into());
                }
                self.running.default_gateway = if cmd == Cmd::IpRoute { gw } else { None };
            }
            Cmd::NameServer => {
                let servers: Option<Vec<Ipv4Addr>> = arg(0).split_whitespace().map(parse_ip).collect();
                match servers {
                    Some(s) if !s.is_empty() && s.len() <= 3 => self.running.name_servers = s,
                    _ => return Err("% Give one to three addresses: ip name-server A.B.C.D [A.B.C.D ...]".into()),
                }
            }
            Cmd::NoNameServer => self.running.name_servers.clear(),
            Cmd::AddrStatic | Cmd::AddrCidr => {
                let (addr, prefix) = if cmd == Cmd::AddrCidr {
                    parse_cidr(arg(0)).ok_or("% Bad address")?
                } else {
                    (parse_ip(arg(0)).ok_or("% Bad address")?, parse_ip(arg(1)).and_then(model::mask_to_prefix).ok_or("% Bad netmask")?)
                };
                if addr.is_unspecified() || addr.is_broadcast() || addr.is_multicast() || addr.is_loopback() || prefix == 0 || prefix > 30 && prefix != 32 {
                    return Err("% That address can't be used on an interface".into());
                }
                self.iface_mut().method = Method::Static(addr, prefix);
            }
            Cmd::AddrDhcp => self.iface_mut().method = Method::Dhcp,
            Cmd::NoAddr => self.iface_mut().method = Method::Unset,
            Cmd::Shutdown => self.iface_mut().shutdown = true,
            Cmd::NoShutdown => self.iface_mut().shutdown = false,
            Cmd::Ssid => {
                model::valid_ssid(arg(0)).map_err(|e| format!("% {}", e))?;
                self.iface_mut().ssid = Some(arg(0).to_string());
            }
            Cmd::NoSsid => self.iface_mut().ssid = None,
            Cmd::Password => {
                model::valid_password(arg(0)).map_err(|e| format!("% {}", e))?;
                self.iface_mut().password = Some(arg(0).to_string());
            }
            Cmd::NoPassword => self.iface_mut().password = None,
        }
        if self.live && self.running != before {
            if !self.root {
                self.running = before;
                return Err("% Changing settings needs root".into());
            }
            for w in net::apply(&self.running, &before) {
                println!("% {}", w);
            }
            save(&self.running, RUNNING, RUNNING_SECRETS)?;
        }
        Ok(())
    }

    fn iface_mut(&mut self) -> &mut model::Interface {
        let name = self.iface.clone();
        self.running.interface_mut(&name)
    }

    fn set_running(&mut self, cfg: Config) {
        let before = std::mem::replace(&mut self.running, cfg);
        if self.live {
            for w in net::apply(&self.running, &before) {
                println!("% {}", w);
            }
            if let Err(e) = save(&self.running, RUNNING, RUNNING_SECRETS) {
                println!("% {}", e);
            }
        }
    }

    /// Back to privileged mode; with changes, run the revert check.
    fn leave_config(&mut self) {
        self.mode = Mode::Priv;
        let Some(entered) = self.entered.take() else { return };
        if !self.live || entered == self.running {
            return;
        }
        println!("Checking the new settings; they revert in {} s unless the network comes up.", self.revert.as_secs());
        let deadline = Instant::now().checked_add(self.revert).unwrap_or_else(Instant::now);
        match net::check(&self.running, &entered, deadline) {
            Ok(()) => match save(&self.running, STARTUP, STARTUP_SECRETS) {
                Ok(()) => println!("Confirmed, and saved as the startup configuration."),
                Err(e) => println!("% Confirmed, but saving failed: {}", e),
            },
            Err(why) => {
                println!("% Check failed: {}.", why);
                self.set_running(entered);
                println!("% Restored the previous settings.");
            }
        }
    }
}

// ------------------------------------------------------------------ show commands

fn show_ip_int_brief(cfg: &Config) {
    println!("{:<12} {:<18} {:<7} {:<12} Protocol", "Interface", "IP-Address", "Method", "Status");
    for name in net::interfaces() {
        let addr = net::address(&name).map(|(a, m)| format!("{}/{}", a, model::mask_to_prefix(m).unwrap_or(0))).unwrap_or_else(|| "unassigned".into());
        let method = match cfg.interfaces.get(&name).map(|i| &i.method) {
            Some(Method::Dhcp) => "dhcp",
            Some(Method::Static(..)) => "static",
            _ => "-",
        };
        let status = if net::admin_up(&name) { "up" } else { "admin down" };
        let proto = if net::carrier(&name) { "up" } else { "down" };
        println!("{:<12} {:<18} {:<7} {:<12} {}", name, addr, method, status, proto);
    }
}

fn show_ip_route() {
    println!("Codes: C - connected, S - static or DHCP default\n");
    match net::default_gateway() {
        Some((gw, _)) => println!("Gateway of last resort is {} to network 0.0.0.0\n", gw),
        None => println!("Gateway of last resort is not set\n"),
    }
    for r in net::routes() {
        let prefix = model::mask_to_prefix(r.mask).unwrap_or(0);
        if r.gateway.is_unspecified() {
            println!("C     {}/{} is directly connected, {}", r.dest, prefix, r.iface);
        } else {
            println!("S*    {}/{} via {}, {}", r.dest, prefix, r.gateway, r.iface);
        }
    }
}

fn show_wlan_scan() -> Result<(), String> {
    let wireless: Vec<String> = net::interfaces().into_iter().filter(|i| net::is_wireless(i)).collect();
    if wireless.is_empty() {
        println!("No Wi-Fi interfaces. (In QEMU, pass a USB or PCI Wi-Fi card through to the VM.)");
        return Ok(());
    }
    for iface in wireless {
        if !net::wpa_running(&iface) {
            net::set_link(&iface, true)?;
            net::start_wpa(&iface, None)?;
        }
        net::wpa_cli(&iface, &["scan"])?;
        std::thread::sleep(Duration::from_secs(4));
        let results = net::wpa_cli(&iface, &["scan_results"])?;
        println!("{}:\n{:<32} {:>7}  Security", iface, "SSID", "Signal");
        for line in results.lines().skip(1) {
            let f: Vec<&str> = line.split('\t').collect();
            let (signal, flags, ssid) = (f.get(2).copied().unwrap_or(""), f.get(3).copied().unwrap_or(""), f.get(4).copied().unwrap_or(""));
            let security = if flags.contains("SAE") {
                "WPA3"
            } else if flags.contains("WPA2") || flags.contains("RSN") {
                "WPA2"
            } else if flags.contains("WPA") {
                "WPA"
            } else {
                "open"
            };
            println!("{:<32} {:>4} dBm  {}", ssid, signal, security);
        }
    }
    Ok(())
}

fn show_version() {
    let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
    let up: u64 = std::fs::read_to_string("/proc/uptime").ok().and_then(|u| u.split('.').next().and_then(|s| s.parse().ok())).unwrap_or(0);
    println!("AstaOS (asta-cli {})", env!("CARGO_PKG_VERSION"));
    println!("Kernel {}", kernel.trim());
    println!("Uptime {} h {} min", up / 3600, (up % 3600) / 60);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd(mode: Mode, line: &str) -> Option<(Cmd, Vec<String>)> {
        parse(mode, line).ok()
    }

    #[test]
    fn unique_prefixes_work_like_ios() {
        assert_eq!(cmd(Mode::Priv, "sh ip int br").map(|c| c.0), Some(Cmd::ShowIpIntBrief));
        assert_eq!(cmd(Mode::Priv, "conf t").map(|c| c.0), Some(Cmd::ConfT));
        assert_eq!(cmd(Mode::Priv, "wr").map(|c| c.0), Some(Cmd::WriteMem));
        assert_eq!(cmd(Mode::Iface, "ip add 192.168.1.50 255.255.255.0"), Some((Cmd::AddrStatic, vec!["192.168.1.50".into(), "255.255.255.0".into()])));
        assert_eq!(cmd(Mode::Iface, "ip add 10.0.0.5/24").map(|c| c.0), Some(Cmd::AddrCidr));
        assert_eq!(cmd(Mode::Iface, "ip add dh").map(|c| c.0), Some(Cmd::AddrDhcp));
        assert_eq!(cmd(Mode::Iface, "do sh ip route"), Some((Cmd::Do, vec!["sh ip route".into()])));
    }

    #[test]
    fn errors_are_specific() {
        assert!(matches!(parse(Mode::Priv, "r"), Err(ParseError::Ambiguous(_))), "reload or rollback");
        assert!(matches!(parse(Mode::Priv, "show ip"), Err(ParseError::Incomplete)));
        assert!(matches!(parse(Mode::Priv, "show bogus"), Err(ParseError::Invalid(5))));
        assert!(matches!(parse(Mode::Exec, "conf t"), Err(ParseError::Invalid(0))), "not in user mode");
        assert!(matches!(parse(Mode::Iface, "ip address 10.0.0.1 255.0.255.0"), Err(ParseError::Invalid(_))), "bad mask");
    }

    #[test]
    fn passwords_keep_their_spaces() {
        assert_eq!(cmd(Mode::Iface, "password  two  spaces here"), Some((Cmd::Password, vec!["two  spaces here".into()])));
    }

    #[test]
    fn help_and_completion() {
        let h: Vec<String> = help(Mode::Priv, "show ").into_iter().map(|x| x.0).collect();
        assert!(h.contains(&"ip".to_string()) && h.contains(&"running-config".to_string()));
        assert_eq!(complete(Mode::Priv, "sh"), Some("show ".into()));
        assert_eq!(complete(Mode::Priv, "show ru"), Some("show running-config ".into()));
        assert_eq!(complete(Mode::Iface, "ip address 10"), None);
    }

    #[test]
    fn config_text_round_trips() {
        let mut s = Session::offline(model::factory_default());
        for line in ["configure terminal", "interface wlan0", "ssid Home Net", "password MySecret1", "ip address 192.168.1.50 255.255.255.0", "exit", "ip route 0.0.0.0 0.0.0.0 192.168.1.1", "ip name-server 1.1.1.1 9.9.9.9", "end"] {
            s.mode = if s.mode == Mode::Exec { Mode::Priv } else { s.mode };
            assert!(s.execute(line).is_ok(), "{}", line);
        }
        let text = s.running.render(false);
        let back = load_text(&text, Some(&s.running.secrets())).unwrap_or_default();
        assert_eq!(back, s.running);
        assert!(!text.contains("MySecret1"));
    }

    #[test]
    fn only_the_default_route() {
        let mut s = Session::offline(Config::default());
        s.mode = Mode::Config;
        assert!(s.execute("ip route 10.0.0.0 255.0.0.0 10.0.2.2").is_err());
        assert!(s.execute("ip route 0.0.0.0 0.0.0.0 10.0.2.2").is_ok());
        assert_eq!(s.running.default_gateway, Some(Ipv4Addr::new(10, 0, 2, 2)));
    }
}
