//! svc: Asta's services.
//!
//!   svc daemon                 run the services the current generation declares (init starts this)
//!   svc status                 what's running
//!   svc start|stop|restart NAME
//!   svc reload                 re-read /current/spec: start new, stop removed, restart changed
//!   svc log NAME [LINES]       a service's output (/persist/var/log/NAME.log)
//!
//! Services restart by their policy (always, on-failure, never) with a backoff
//! from 1 s doubling to 30 s. The control socket is root-only; status is
//! readable by everyone in /run/asta/svc.status.
//!
//! Not yet: per-service users, cgroups and namespaces (services run as root).

#![forbid(unsafe_code)]

use asta_sys::spec::{self as spec, Service, Spec};
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::{Child, Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

const SOCKET: &str = "/run/asta/svc.sock";
const STATUS: &str = "/run/asta/svc.status";
const LOGS: &str = "/persist/var/log";
const SPEC: &str = "/persist/current/spec";
const MAX_LOG: u64 = 1024 * 1024;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match a.as_slice() {
        ["daemon"] => daemon(),
        ["status"] => {
            // Readable by everyone, so works without root.
            print!("{}", fs::read_to_string(STATUS).unwrap_or_else(|_none| "no services (svc daemon isn't running)\n".into()));
            Ok(())
        }
        ["log", name] => show_log(name, 50),
        ["log", name, n] => show_log(name, n.parse().unwrap_or(50)),
        [cmd @ ("start" | "stop" | "restart"), name] => ask(&format!("{} {}", cmd, name)),
        ["reload"] => ask("reload"),
        _ => Err("usage: svc status | start|stop|restart NAME | reload | log NAME [LINES] | daemon".into()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("svc: {}", e);
            ExitCode::FAILURE
        }
    }
}

fn show_log(name: &str, lines: usize) -> Result<(), String> {
    if !spec::valid_name(name) {
        return Err("bad service name".into());
    }
    let text = fs::read_to_string(format!("{}/{}.log", LOGS, name)).map_err(|e| format!("{}: {}", name, e))?;
    let all: Vec<&str> = text.lines().collect();
    for l in all.iter().skip(all.len().saturating_sub(lines.min(10_000))) {
        println!("{}", l);
    }
    Ok(())
}

fn ask(cmd: &str) -> Result<(), String> {
    let mut s = UnixStream::connect(SOCKET).map_err(|e| format!("{}: {} (needs root, and svc daemon running)", SOCKET, e))?;
    s.set_read_timeout(Some(Duration::from_secs(30))).map_err(|e| e.to_string())?;
    writeln!(s, "{}", cmd).map_err(|e| e.to_string())?;
    let mut reply = String::new();
    BufReader::new(s.take_reader()).read_line(&mut reply).map_err(|e| e.to_string())?;
    let reply = reply.trim();
    match reply.strip_prefix("ok") {
        Some(rest) => {
            println!("{}", rest.trim());
            Ok(())
        }
        None => Err(reply.trim_start_matches("error ").to_string()),
    }
}

trait TakeReader {
    fn take_reader(self) -> std::io::Take<UnixStream>;
}
impl TakeReader for UnixStream {
    fn take_reader(self) -> std::io::Take<UnixStream> {
        std::io::Read::take(self, 4096)
    }
}

struct Running {
    svc: Service,
    child: Option<Child>,
    wanted: bool,
    started: Instant,
    backoff: Duration,
    next_start: Option<Instant>,
    last: String,
    restarts: u64,
}

fn open_log(name: &str) -> Result<fs::File, String> {
    fs::create_dir_all(LOGS).map_err(|e| e.to_string())?;
    let path = format!("{}/{}.log", LOGS, name);
    if fs::metadata(&path).map(|m| m.len() > MAX_LOG).unwrap_or(false) {
        let _ = fs::rename(&path, format!("{}.1", path));
    }
    fs::OpenOptions::new().create(true).append(true).open(&path).map_err(|e| format!("{}: {}", path, e))
}

fn start(name: &str, r: &mut Running) {
    let Some((prog, args)) = r.svc.exec.split_first() else { return };
    let log = match open_log(name) {
        Ok(f) => f,
        Err(e) => {
            r.last = e;
            return;
        }
    };
    let err = match log.try_clone() {
        Ok(f) => f,
        Err(e) => {
            r.last = e.to_string();
            return;
        }
    };
    match Command::new(prog).args(args).env("PATH", "/current/bin:/usr/bin:/asta").stdin(Stdio::null()).stdout(log).stderr(err).spawn() {
        Ok(c) => {
            r.last = format!("running (pid {}, restarts {})", c.id(), r.restarts);
            r.child = Some(c);
            r.started = Instant::now();
        }
        Err(e) => r.last = format!("can't start: {}", e),
    }
}

fn stop(r: &mut Running) {
    if let Some(mut c) = r.child.take() {
        let _ = c.kill();
        let _ = c.wait();
    }
    r.last = "stopped".into();
}

fn load() -> BTreeMap<String, Service> {
    fs::read_to_string(SPEC).ok().and_then(|t| Spec::parse(&t).ok()).map(|s| s.services).unwrap_or_default()
}

fn reload(services: &mut BTreeMap<String, Running>) {
    let want = load();
    let gone: Vec<String> = services.keys().filter(|k| !want.contains_key(*k)).cloned().collect();
    for name in gone {
        if let Some(mut r) = services.remove(&name) {
            stop(&mut r);
        }
    }
    for (name, svc) in want {
        // /current/bin paths stay the same across generations, so "changed"
        // also means "the program it points at was rebuilt".
        let target = |s: &Service| s.exec.first().and_then(|p| fs::canonicalize(p).ok());
        match services.get_mut(&name) {
            Some(r) if r.svc == svc && r.child.as_ref().is_some() && r.last.starts_with("running") && target(&r.svc) == r.started_target() => {}
            Some(r) => {
                stop(r);
                r.svc = svc;
                r.wanted = true;
                r.backoff = Duration::from_secs(1);
                start(&name, r);
            }
            None => {
                let mut r = Running { svc, child: None, wanted: true, started: Instant::now(), backoff: Duration::from_secs(1), next_start: None, last: String::new(), restarts: 0 };
                start(&name, &mut r);
                services.insert(name, r);
            }
        }
    }
}

impl Running {
    fn started_target(&self) -> Option<std::path::PathBuf> {
        self.child.as_ref().and_then(|c| fs::read_link(format!("/proc/{}/exe", c.id())).ok())
    }
}

fn write_status(services: &BTreeMap<String, Running>) {
    let mut s = String::new();
    for (name, r) in services {
        s.push_str(&format!("{:<20} {}\n", name, if r.last.is_empty() { "starting" } else { &r.last }));
    }
    if s.is_empty() {
        s = "no services declared in /current/spec\n".into();
    }
    let _ = fs::write(format!("{}.new", STATUS), &s).and_then(|()| fs::rename(format!("{}.new", STATUS), STATUS));
}

fn daemon() -> Result<(), String> {
    fs::create_dir_all("/run/asta").map_err(|e| e.to_string())?;
    let _ = fs::remove_file(SOCKET);
    let listener = UnixListener::bind(SOCKET).map_err(|e| format!("{}: {}", SOCKET, e))?;
    fs::set_permissions(SOCKET, fs::Permissions::from_mode(0o600)).map_err(|e| e.to_string())?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let mut services: BTreeMap<String, Running> = BTreeMap::new();
    reload(&mut services);
    loop {
        // Exits and restarts.
        for (name, r) in services.iter_mut() {
            if let Some(c) = r.child.as_mut() {
                if let Ok(Some(status)) = c.try_wait() {
                    r.child = None;
                    let failed = !status.success();
                    r.last = format!("exited ({})", status);
                    let again = r.wanted && (r.svc.restart == "always" || (r.svc.restart == "on-failure" && failed));
                    if again {
                        if r.started.elapsed() > Duration::from_secs(60) {
                            r.backoff = Duration::from_secs(1);
                        }
                        r.next_start = Instant::now().checked_add(r.backoff);
                        r.restarts = r.restarts.saturating_add(1);
                        r.backoff = r.backoff.saturating_mul(2).min(Duration::from_secs(30));
                        r.last = format!("exited ({}), restarting in {} s", status, r.backoff.as_secs());
                    }
                }
            }
            if r.next_start.is_some_and(|t| Instant::now() >= t) {
                r.next_start = None;
                start(name, r);
            }
        }
        // Commands.
        while let Ok((stream, _)) = listener.accept() {
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut line = String::new();
            let mut reader = BufReader::new(std::io::Read::take(&stream, 512));
            let _ = reader.read_line(&mut line);
            let words: Vec<&str> = line.split_whitespace().collect();
            let reply = match words.as_slice() {
                ["reload"] => {
                    reload(&mut services);
                    "ok reloaded".to_string()
                }
                [cmd, name] => match services.get_mut(*name) {
                    None => format!("error no service {}", name),
                    Some(r) => {
                        match *cmd {
                            "stop" => {
                                r.wanted = false;
                                stop(r);
                            }
                            "start" | "restart" => {
                                r.wanted = true;
                                stop(r);
                                r.backoff = Duration::from_secs(1);
                                start(name, r);
                            }
                            _ => {}
                        }
                        format!("ok {} {}", name, r.last)
                    }
                },
                _ => "error unknown command".into(),
            };
            let mut s = &stream;
            let _ = writeln!(s, "{}", reply);
        }
        write_status(&services);
        std::thread::sleep(Duration::from_millis(250));
    }
}
