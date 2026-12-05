//! asta-cli: Asta's network CLI, in the style of Cisco IOS.
//!
//!   asta-cli                      interactive (asta> prompt)
//!   asta-cli -c "CMD; CMD; ..."   run commands (starts in privileged mode as root)
//!   asta-cli apply [--wait SECS]  at boot: apply the saved settings
//!   asta-cli dhcp-client IFACE    the DHCP client (started by asta-cli itself)
//!   --revert SECS                 revert timer for config changes (default 45)
//!
//! Works with no model and no network: it's the way in when nothing else is.

#![forbid(unsafe_code)]

mod cli;
mod dhcp;
mod edit;
mod model;
mod net;
mod ping;

use cli::{Mode, Session};
use std::io::BufRead;
use std::os::unix::fs::MetadataExt;
use std::process::ExitCode;
use std::time::{Duration, Instant};

fn is_root() -> bool {
    std::fs::metadata("/proc/self").map(|m| m.uid() == 0).unwrap_or(false)
}

fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut revert = Duration::from_secs(45);
    if let Some(i) = args.iter().position(|a| a == "--revert") {
        let secs = args.get(i.saturating_add(1)).and_then(|s| s.parse::<u64>().ok()).filter(|s| (5..=600).contains(s));
        let Some(secs) = secs else {
            eprintln!("asta-cli: --revert needs 5 to 600 seconds");
            return ExitCode::from(2);
        };
        revert = Duration::from_secs(secs);
        args.drain(i..i.saturating_add(2));
    }
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    let code = match a.as_slice() {
        [] => interactive(revert),
        ["-c", script] => batch(script, revert),
        ["apply"] => apply(0),
        ["apply", "--wait", secs] => apply(secs.parse().unwrap_or(0)),
        ["dhcp-client", iface] if model::valid_interface_name(iface) => dhcp_client(iface),
        _ => {
            eprintln!("usage: asta-cli [--revert SECS] [-c \"CMD; CMD\"] | asta-cli apply [--wait SECS]");
            2
        }
    };
    ExitCode::from(code)
}

fn session(revert: Duration) -> Result<Session, String> {
    let mut s = Session::offline(cli::load_running()?);
    s.live = true;
    s.root = is_root();
    s.revert = revert;
    Ok(s)
}

fn interactive(revert: Duration) -> u8 {
    let mut s = match session(revert) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("asta-cli: {}", e);
            return 1;
        }
    };
    println!("Asta network CLI. Type ? for help, enable for changes, exit to leave.");
    let mut editor = edit::Editor::new();
    let stdin = std::io::stdin();
    let mut plain = stdin.lock().lines();
    while !s.quit {
        let line = match editor.as_mut() {
            Some(ed) => {
                let mode = s.mode;
                match ed.read(&s.prompt(), |l| cli::complete(mode, l), |l| cli::help(mode, l)) {
                    edit::Input::Line(l) => l,
                    edit::Input::Interrupt => {
                        if matches!(s.mode, Mode::Config | Mode::Iface) {
                            "end".to_string()
                        } else {
                            continue;
                        }
                    }
                    edit::Input::Eof => break,
                }
            }
            None => match plain.next() {
                Some(Ok(l)) => l,
                _ => break,
            },
        };
        // In raw mode, program output needs CR before LF; the editor is
        // dropped back to cooked mode around each command for that reason.
        let ed = editor.take();
        drop(ed);
        if let Err(e) = s.execute(&line) {
            println!("{}", e);
        }
        editor = if editor.is_none() && plain_is_tty() { edit::Editor::new() } else { editor };
    }
    0
}

fn plain_is_tty() -> bool {
    use std::os::fd::AsFd;
    asta_sys::termios(std::io::stdin().as_fd()).is_ok()
}

fn batch(script: &str, revert: Duration) -> u8 {
    let mut s = match session(revert) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("asta-cli: {}", e);
            return 1;
        }
    };
    s.mode = if s.root { Mode::Priv } else { Mode::Exec };
    let mut failed = false;
    for cmd in script.split([';', '\n']) {
        let cmd = cmd.trim();
        if cmd.is_empty() {
            continue;
        }
        println!("{}{}", s.prompt(), cmd);
        if let Err(e) = s.execute(cmd) {
            println!("{}", e);
            failed = true;
        }
        if s.quit {
            break;
        }
    }
    // Leaving a script in config mode still runs the revert check.
    if matches!(s.mode, Mode::Config | Mode::Iface) {
        let _ = s.execute("end");
    }
    u8::from(failed)
}

/// At boot: apply the saved settings (factory default: DHCP on eth0), and
/// optionally wait for DHCP interfaces to get an address.
fn apply(wait: u64) -> u8 {
    let cfg = match cli::load_startup() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("asta-cli: saved settings unreadable ({}); using the factory default", e);
            model::factory_default()
        }
    };
    let _ = std::fs::create_dir_all(net::RUN_DIR);
    for w in net::apply(&cfg, &model::Config::default()) {
        eprintln!("asta-cli: {}", w);
    }
    if let Err(e) = cli::save(&cfg, cli::RUNNING, cli::RUNNING_SECRETS) {
        eprintln!("asta-cli: {}", e);
    }
    let dhcp: Vec<&String> = cfg.interfaces.iter().filter(|(n, i)| i.method == model::Method::Dhcp && !i.shutdown && net::exists(n)).map(|(n, _)| n).collect();
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(wait) && !dhcp.iter().all(|n| net::address(n).is_some()) {
        std::thread::sleep(Duration::from_millis(200));
    }
    for n in &dhcp {
        match net::address(n) {
            Some((a, m)) => println!("asta-cli: {} has {}/{} by DHCP", n, a, model::mask_to_prefix(m).unwrap_or(0)),
            None if wait > 0 => println!("asta-cli: {} has no DHCP lease yet (the client keeps trying)", n),
            None => {}
        }
    }
    0
}

fn apply_lease(iface: &str, lease: &dhcp::Lease) {
    // A lease is checked like a typed-in address: no loopback, broadcast,
    // multicast or unspecified addresses, and a real prefix.
    let a = lease.address;
    if a.is_unspecified() || a.is_loopback() || a.is_broadcast() || a.is_multicast() || lease.prefix == 0 || lease.prefix > 32 || a.octets().first() == Some(&0) {
        eprintln!("asta-cli dhcp: ignoring an unusable lease ({}/{})", a, lease.prefix);
        return;
    }
    if let Err(e) = net::set_address(iface, lease.address, lease.prefix) {
        eprintln!("asta-cli dhcp: {}", e);
        return;
    }
    let running = cli::load_running().unwrap_or_default();
    if running.default_gateway.is_none() {
        if let Some(router) = lease.router {
            if let Err(e) = net::set_default_route(Some(router)) {
                eprintln!("asta-cli dhcp: {}", e);
            }
        }
    }
    // Behind the host's egress proxy no DNS server is reachable, and the
    // proxy resolves names, so keep "no DNS" there.
    if running.name_servers.is_empty() && !lease.dns.is_empty() && !net::behind_egress_proxy() {
        if let Err(e) = net::write_resolv(&lease.dns) {
            eprintln!("asta-cli dhcp: {}", e);
        }
    }
    let dns: Vec<String> = lease.dns.iter().map(|d| d.to_string()).collect();
    let info = format!(
        "address {}/{}\nrouter {}\ndns {}\nserver {}\nseconds {}\n",
        lease.address,
        lease.prefix,
        lease.router.map(|r| r.to_string()).unwrap_or_else(|| "-".into()),
        dns.join(" "),
        lease.server,
        lease.seconds
    );
    let _ = net::write_atomic(&net::lease_file(iface), &info, 0o644);
}

fn dhcp_client(iface: &str) -> u8 {
    let client = match dhcp::Client::new(iface) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("asta-cli dhcp: {}", e);
            return 1;
        }
    };
    loop {
        let mut lease = match client.acquire(5) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("asta-cli dhcp: {}; trying again in 30 s", e);
                std::thread::sleep(Duration::from_secs(30));
                continue;
            }
        };
        apply_lease(iface, &lease);
        // Renew at half the lease (at least every 30 s, at most once a day).
        loop {
            let half = u64::from(lease.seconds / 2).clamp(30, 86_400);
            std::thread::sleep(Duration::from_secs(half));
            match client.renew(&lease) {
                Ok(Some(l)) => {
                    if l.address != lease.address || l.prefix != lease.prefix || l.router != lease.router {
                        apply_lease(iface, &l);
                    }
                    lease = l;
                }
                _ => break, // start over with a fresh discover
            }
        }
    }
}
