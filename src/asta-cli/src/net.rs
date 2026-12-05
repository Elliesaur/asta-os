//! Applying a configuration to the kernel, and reading the network's state.
//!
//! Background helpers (the DHCP client, wpa_supplicant) are tracked by pid
//! files in /run/asta; before signalling one we check its command line, so a
//! reused pid is never killed by mistake.

use crate::model::{prefix_to_mask, Config, Interface, Method};
use std::fs;
use std::net::{Ipv4Addr, UdpSocket};
use std::os::fd::AsFd;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const RUN_DIR: &str = "/run/asta";
pub const WPA_CTRL: &str = "/run/asta/wpa";
const NO_DNS: &str = "# No DNS server: the VM reaches the web only through the host's egress proxy\n\
# (HTTPS_PROXY), which resolves names itself. Lookups here fail at once.\n\
# asta-cli replaces this file when you configure a real network.\n";

fn ioctl_socket() -> Result<UdpSocket, String> {
    UdpSocket::bind("0.0.0.0:0").map_err(|e| format!("socket: {}", e))
}

/// Ethernet and Wi-Fi interfaces (ARP hardware type 1), sorted: not loopback,
/// tunnels or the Wi-Fi simulator's monitor interface.
pub fn interfaces() -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir("/sys/class/net")
        .map(|d| {
            d.flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| read_sys(n, "type").as_deref() == Some("1"))
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

pub fn exists(iface: &str) -> bool {
    fs::metadata(format!("/sys/class/net/{}", iface)).is_ok()
}

pub fn is_wireless(iface: &str) -> bool {
    fs::metadata(format!("/sys/class/net/{}/wireless", iface)).is_ok() || fs::metadata(format!("/sys/class/net/{}/phy80211", iface)).is_ok()
}

fn read_sys(iface: &str, file: &str) -> Option<String> {
    fs::read_to_string(format!("/sys/class/net/{}/{}", iface, file)).ok().map(|s| s.trim().to_string())
}

pub fn admin_up(iface: &str) -> bool {
    read_sys(iface, "flags").and_then(|f| u32::from_str_radix(f.trim_start_matches("0x"), 16).ok()).is_some_and(|f| f & 1 == 1)
}

pub fn carrier(iface: &str) -> bool {
    read_sys(iface, "carrier").as_deref() == Some("1")
}

pub fn address(iface: &str) -> Option<(Ipv4Addr, Ipv4Addr)> {
    let sock = ioctl_socket().ok()?;
    asta_sys::interface_address(sock.as_fd(), iface).ok().flatten()
}

pub struct Route {
    pub iface: String,
    pub dest: Ipv4Addr,
    pub gateway: Ipv4Addr,
    pub mask: Ipv4Addr,
}

fn hex_ip(s: &str) -> Option<Ipv4Addr> {
    // /proc/net/route prints addresses as host-order (little-endian) hex.
    u32::from_str_radix(s, 16).ok().map(|v| Ipv4Addr::from(v.to_le_bytes()))
}

pub fn routes() -> Vec<Route> {
    let text = fs::read_to_string("/proc/net/route").unwrap_or_default();
    text.lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            Some(Route { iface: f.first()?.to_string(), dest: hex_ip(f.get(1)?)?, gateway: hex_ip(f.get(2)?)?, mask: hex_ip(f.get(7)?)? })
        })
        .collect()
}

pub fn default_gateway() -> Option<(Ipv4Addr, String)> {
    routes().into_iter().find(|r| r.dest.is_unspecified() && r.mask.is_unspecified()).map(|r| (r.gateway, r.iface))
}

pub fn set_link(iface: &str, up: bool) -> Result<(), String> {
    let sock = ioctl_socket()?;
    asta_sys::set_interface_up(sock.as_fd(), iface, up).map_err(|e| format!("{}: {}", iface, e))
}

pub fn set_address(iface: &str, addr: Ipv4Addr, prefix: u8) -> Result<(), String> {
    let sock = ioctl_socket()?;
    asta_sys::set_interface_address(sock.as_fd(), iface, addr, prefix_to_mask(prefix)).map_err(|e| format!("{}: {}", iface, e))
}

pub fn clear_address(iface: &str) -> Result<(), String> {
    if address(iface).is_none() {
        return Ok(());
    }
    let sock = ioctl_socket()?;
    asta_sys::set_interface_address(sock.as_fd(), iface, Ipv4Addr::UNSPECIFIED, Ipv4Addr::UNSPECIFIED).map_err(|e| format!("{}: {}", iface, e))
}

/// Make `gateway` the only default route (None: remove default routes).
pub fn set_default_route(gateway: Option<Ipv4Addr>) -> Result<(), String> {
    let sock = ioctl_socket()?;
    for r in routes().iter().filter(|r| r.dest.is_unspecified() && r.mask.is_unspecified()) {
        let _ = asta_sys::delete_route(sock.as_fd(), Ipv4Addr::UNSPECIFIED, Ipv4Addr::UNSPECIFIED, r.gateway);
    }
    if let Some(gw) = gateway {
        asta_sys::add_route(sock.as_fd(), Ipv4Addr::UNSPECIFIED, Ipv4Addr::UNSPECIFIED, gw)
            .map_err(|e| format!("default route via {}: {} (is it on a connected network?)", gw, e))?;
    }
    Ok(())
}

pub fn write_resolv(servers: &[Ipv4Addr]) -> Result<(), String> {
    let text = if servers.is_empty() {
        NO_DNS.to_string()
    } else {
        let mut t = String::from("# Written by asta-cli (ip name-server, or DHCP)\n");
        for s in servers.iter().take(3) {
            t.push_str(&format!("nameserver {}\n", s));
        }
        t
    };
    write_atomic("/etc/resolv.conf", &text, 0o644)
}

pub fn write_atomic(path: &str, text: &str, mode: u32) -> Result<(), String> {
    use std::io::Write;
    let tmp = format!("{}.new", path);
    let mut f = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(mode).open(&tmp).map_err(|e| format!("{}: {}", tmp, e))?;
    f.write_all(text.as_bytes()).map_err(|e| format!("{}: {}", tmp, e))?;
    f.sync_all().map_err(|e| format!("{}: {}", tmp, e))?;
    fs::rename(&tmp, path).map_err(|e| format!("{}: {}", path, e))
}

/// True when the VM sits behind the host's egress proxy (QEMU user networking
/// with restrict=on), where no DNS server is ever reachable.
pub fn behind_egress_proxy() -> bool {
    fs::metadata("/sys/firmware/qemu_fw_cfg/by_name/opt/asta/egress/raw").is_ok()
}

// ------------------------------------------------------------------ helper processes

fn pid_file(kind: &str, iface: &str) -> String {
    format!("{}/{}-{}.pid", RUN_DIR, kind, iface)
}

/// The pid in `file`, only if that process's command line still contains `marker`.
fn live_pid(file: &str, marker: &[&str]) -> Option<i32> {
    let pid: i32 = fs::read_to_string(file).ok()?.trim().parse().ok()?;
    let cmdline = fs::read(format!("/proc/{}/cmdline", pid)).ok()?;
    let args: Vec<&[u8]> = cmdline.split(|b| *b == 0).collect();
    marker.iter().all(|m| args.contains(&m.as_bytes())).then_some(pid)
}

fn stop(file: &str, marker: &[&str]) {
    if let Some(pid) = live_pid(file, marker) {
        let _ = asta_sys::kill(pid, asta_sys::SIGTERM);
        let start = Instant::now();
        while fs::metadata(format!("/proc/{}", pid)).is_ok() && start.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    let _ = fs::remove_file(file);
}

pub fn dhcp_running(iface: &str) -> bool {
    live_pid(&pid_file("dhcp", iface), &["dhcp-client", iface]).is_some()
}

pub fn start_dhcp(iface: &str) -> Result<(), String> {
    if dhcp_running(iface) {
        return Ok(());
    }
    fs::create_dir_all(RUN_DIR).map_err(|e| e.to_string())?;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    // A background process must not hold our stdout/stderr open (whoever
    // runs asta-cli would wait for them forever): it logs to its own file,
    // in its own process group.
    let log = fs::OpenOptions::new().create(true).append(true).open(format!("{}/dhcp-{}.log", RUN_DIR, iface)).map_err(|e| e.to_string())?;
    let child = Command::new(exe)
        .args(["dhcp-client", iface])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log)
        .process_group(0)
        .spawn()
        .map_err(|e| format!("can't start the DHCP client: {}", e))?;
    write_atomic(&pid_file("dhcp", iface), &format!("{}\n", child.id()), 0o644)
}

pub fn stop_dhcp(iface: &str) {
    stop(&pid_file("dhcp", iface), &["dhcp-client", iface]);
    let _ = fs::remove_file(lease_file(iface));
}

pub fn lease_file(iface: &str) -> String {
    format!("{}/dhcp-{}.lease", RUN_DIR, iface)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

fn wpa_conf(ssid: &str, password: Option<&str>) -> String {
    // SSID as hex: no quoting to get wrong. Passwords were checked to contain
    // no `"` or `\`, so the quoted forms are exact.
    let mut c = format!("ctrl_interface=DIR={} GROUP=0\nupdate_config=0\nnetwork={{\n  ssid={}\n  scan_ssid=1\n", WPA_CTRL, hex(ssid.as_bytes()));
    match password {
        Some(p) => c.push_str(&format!("  key_mgmt=WPA-PSK WPA-PSK-SHA256 SAE\n  psk=\"{p}\"\n  sae_password=\"{p}\"\n  ieee80211w=1\n")),
        None => c.push_str("  key_mgmt=NONE\n"),
    }
    c.push_str("}\n");
    c
}

pub fn wpa_running(iface: &str) -> bool {
    live_pid(&pid_file("wpa", iface), &["/usr/bin/wpa_supplicant"]).is_some()
}

/// Start wpa_supplicant for `iface`, with a network (or none: scanning only).
pub fn start_wpa(iface: &str, network: Option<(&str, Option<&str>)>) -> Result<(), String> {
    stop_wpa(iface);
    fs::create_dir_all(WPA_CTRL).map_err(|e| e.to_string())?;
    let conf_path = format!("{}/wpa-{}.conf", RUN_DIR, iface);
    let conf = match network {
        Some((ssid, pass)) => wpa_conf(ssid, pass),
        None => format!("ctrl_interface=DIR={} GROUP=0\nupdate_config=0\n", WPA_CTRL),
    };
    write_atomic(&conf_path, &conf, 0o600)?;
    let status = Command::new("/usr/bin/wpa_supplicant")
        .args(["-B", "-D", "nl80211", "-i", iface, "-c", &conf_path, "-P", &pid_file("wpa", iface)])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("can't start wpa_supplicant: {}", e))?;
    if !status.status.success() {
        return Err(format!("wpa_supplicant failed: {}", String::from_utf8_lossy(&status.stderr).trim()));
    }
    Ok(())
}

pub fn stop_wpa(iface: &str) {
    stop(&pid_file("wpa", iface), &["/usr/bin/wpa_supplicant"]);
}

pub fn wpa_cli(iface: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new("/usr/bin/wpa_cli")
        .args(["-p", WPA_CTRL, "-i", iface])
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("wpa_cli: {}", e))?;
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn wpa_state(iface: &str) -> Option<String> {
    let status = wpa_cli(iface, &["status"]).ok()?;
    status.lines().find_map(|l| l.strip_prefix("wpa_state=")).map(str::to_string)
}

// ------------------------------------------------------------------ applying a configuration

/// Bring the system in line with `cfg`, given what was applied before.
/// Returns warnings; nothing here is fatal for other interfaces.
pub fn apply(cfg: &Config, before: &Config) -> Vec<String> {
    let mut warnings = Vec::new();
    let mut warn = |r: Result<(), String>| {
        if let Err(e) = r {
            warnings.push(e);
        }
    };
    for (name, iface) in &cfg.interfaces {
        if !exists(name) {
            warn(Err(format!("{}: no such interface (yet); the settings are kept", name)));
            continue;
        }
        let old = before.interfaces.get(name).cloned().unwrap_or_default();
        apply_interface(name, iface, &old, &mut warn);
    }
    // Interfaces dropped from the configuration: leave them unconfigured.
    for name in before.interfaces.keys().filter(|n| !cfg.interfaces.contains_key(*n)) {
        stop_dhcp(name);
        stop_wpa(name);
        warn(clear_address(name));
    }
    if cfg.default_gateway.is_some() || before.default_gateway.is_some() {
        warn(set_default_route(cfg.default_gateway));
    }
    if cfg.name_servers != before.name_servers {
        warn(write_resolv(&cfg.name_servers));
    }
    warnings
}

fn apply_interface(name: &str, iface: &Interface, old: &Interface, warn: &mut impl FnMut(Result<(), String>)) {
    if iface.shutdown {
        stop_dhcp(name);
        stop_wpa(name);
        warn(clear_address(name));
        warn(set_link(name, false));
        return;
    }
    warn(set_link(name, true));
    if is_wireless(name) {
        let wanted = iface.ssid.as_deref().map(|s| (s, iface.password.as_deref()));
        let changed = iface.ssid != old.ssid || iface.password != old.password || old.shutdown;
        match wanted {
            Some(net) if changed || !wpa_running(name) => warn(start_wpa(name, Some(net))),
            None if old.ssid.is_some() => stop_wpa(name),
            _ => {}
        }
    }
    let method_changed = iface.method != old.method || old.shutdown;
    match &iface.method {
        Method::Dhcp => {
            if method_changed && !matches!(old.method, Method::Dhcp) {
                warn(clear_address(name));
            }
            warn(start_dhcp(name));
        }
        Method::Static(addr, prefix) => {
            stop_dhcp(name);
            if method_changed || address(name).map(|(a, _)| a) != Some(*addr) {
                warn(set_address(name, *addr, *prefix));
            }
        }
        Method::Unset => {
            stop_dhcp(name);
            warn(clear_address(name));
        }
    }
}

// ------------------------------------------------------------------ checking a change

/// The revert timer's check: every configured, enabled interface that
/// changed has its link and an address, and the default gateway answers
/// (it resolves over ARP, which every IP host does). Waits until `deadline`.
pub fn check(cfg: &Config, before: &Config, deadline: Instant) -> Result<(), String> {
    let changed: Vec<&String> = cfg
        .interfaces
        .iter()
        .filter(|(n, i)| before.interfaces.get(*n) != Some(i) && !i.shutdown && i.method != Method::Unset)
        .map(|(n, _)| n)
        .collect();
    for name in &changed {
        if !exists(name) {
            return Err(format!("{} doesn't exist", name));
        }
        wait_until(deadline, || if is_wireless(name) { wpa_state(name).as_deref() == Some("COMPLETED") } else { carrier(name) })
            .map_err(|_timeout| if is_wireless(name) { format!("{} didn't join the Wi-Fi network", name) } else { format!("{} has no link", name) })?;
        wait_until(deadline, || address(name).is_some()).map_err(|_timeout| format!("{} got no address", name))?;
    }
    let gateway_changed = cfg.default_gateway != before.default_gateway;
    if !changed.is_empty() || gateway_changed {
        let gw = cfg.default_gateway.or_else(|| default_gateway().map(|(g, _)| g));
        if let Some(gw) = gw {
            wait_until(deadline, || gateway_answers(gw)).map_err(|_timeout| format!("the gateway {} doesn't answer", gw))?;
        }
    }
    Ok(())
}

fn wait_until(deadline: Instant, mut ok: impl FnMut() -> bool) -> Result<(), ()> {
    loop {
        if ok() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Nudge the kernel to resolve `gw` over ARP, then see whether it did.
pub fn gateway_answers(gw: Ipv4Addr) -> bool {
    if let Ok(s) = UdpSocket::bind("0.0.0.0:0") {
        let _ = s.send_to(b"asta", (gw, 9));
    }
    std::thread::sleep(Duration::from_millis(200));
    let arp = fs::read_to_string("/proc/net/arp").unwrap_or_default();
    arp.lines().skip(1).any(|l| {
        let f: Vec<&str> = l.split_whitespace().collect();
        f.first() == Some(&gw.to_string().as_str()) && f.get(2).is_some_and(|flags| *flags == "0x2" || *flags == "0x6")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wpa_config_is_quoting_safe() {
        let c = wpa_conf("Café \"Net\"", Some("MySecret1"));
        assert!(c.contains("ssid=436166c3a920224e657422\n"), "{}", c);
        assert!(c.contains("psk=\"MySecret1\""));
        assert!(!c.contains("Café"));
        assert!(wpa_conf("Open", None).contains("key_mgmt=NONE"));
    }

    #[test]
    fn route_addresses_decode() {
        assert_eq!(hex_ip("0202000A"), Some(Ipv4Addr::new(10, 0, 2, 2)));
        assert_eq!(hex_ip("zz"), None);
    }
}
