#![forbid(unsafe_code)]
//! Asta's native agent (M0).
//!
//! Interactive mode: a prompt on the console that talks to the model through
//! keyproxy and can use three file tools.
//!
//! Test mode: runs the basic-test checks. It never decides pass or fail
//! itself: it reports raw facts as JSON lines on the `asta.ctl` virtio-serial
//! port, and the host's test runner sends back a verdict for each check.

mod consoles;
mod direct;

use agent_core::api::{Config, Delta};
use agent_core::json::Json;
use agent_core::{Agent, Tool, ToolOutput};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::time::Duration;

const SYSTEM: &str = "You are Asta's native agent, running inside a small Linux virtual machine \
with no shell. You can read, write and list files with your tools. Use the tools whenever a \
question is about this machine; never guess. Keep answers short.";

const TOOLS: &[Tool] = &[
    Tool {
        name: "read_file",
        description: "Read a text file and return its contents (at most 64 KB).",
        schema: r#"{"type":"object","properties":{"path":{"type":"string","description":"Absolute path"}},"required":["path"]}"#,
    },
    Tool {
        name: "write_file",
        description: "Create or overwrite a file with exactly the given content.",
        schema: r#"{"type":"object","properties":{"path":{"type":"string","description":"Absolute path"},"content":{"type":"string"}},"required":["path","content"]}"#,
    },
    Tool {
        name: "list_dir",
        description: "List the entries of a directory, one per line; directories end with /.",
        schema: r#"{"type":"object","properties":{"path":{"type":"string","description":"Absolute path"}},"required":["path"]}"#,
    },
];

const RESCUE_SYSTEM: &str = "You are Asta's rescue agent. Asta is a self-editing operating system in a \
virtual machine, and something is broken, perhaps Claude Code itself, so the person can't use their \
usual shell. You run as root and can run shell commands. How Asta works: /src is the OS source \
(git), /system.spec lists components, services and checks; `gen log` shows generations (* = current, \
r = last release); `gen rollback N` makes a new generation from release N's builds (add `--only \
COMPONENT` for one part); `gen check` runs every check; `svc status` and `svc log NAME` show \
services; logs are in /persist/var/log. Diagnose first: run gen log, gen check and look at what \
fails. Prefer the smallest safe repair (usually rolling back the generation or component that \
broke it). After a rollback the new generation is on probation for up to two minutes: wait for it \
(sleep, then gen log) and confirm with gen check that everything passes. Say what was wrong and \
what you did, in a few sentences.";

/// The rescue agent's tools: the file tools plus running commands.
const RESCUE_TOOLS: &[Tool] = &[
    Tool {
        name: "read_file",
        description: "Read a text file and return its contents (at most 64 KB).",
        schema: r#"{"type":"object","properties":{"path":{"type":"string","description":"Absolute path"}},"required":["path"]}"#,
    },
    Tool {
        name: "write_file",
        description: "Create or overwrite a file with exactly the given content.",
        schema: r#"{"type":"object","properties":{"path":{"type":"string","description":"Absolute path"},"content":{"type":"string"}},"required":["path","content"]}"#,
    },
    Tool {
        name: "list_dir",
        description: "List the entries of a directory, one per line; directories end with /.",
        schema: r#"{"type":"object","properties":{"path":{"type":"string","description":"Absolute path"}},"required":["path"]}"#,
    },
    Tool {
        name: "run_command",
        description: "Run a shell command (bash) as root and return its output (stdout and stderr, at most 32 KB). Stops it after 300 seconds.",
        schema: r#"{"type":"object","properties":{"command":{"type":"string"}},"required":["command"]}"#,
    },
];

/// Largest amount of a file `read_file` returns. Reading stops there, so
/// endless files such as /dev/zero can't exhaust memory.
const READ_LIMIT: u64 = 64 * 1024;

fn run_tool(name: &str, input: &Json) -> ToolOutput {
    let fail = |msg: String| ToolOutput { content: msg, is_error: true };
    if name == "run_command" {
        let Some(cmd) = input.str("command") else {
            return fail("run_command needs a \"command\" string".into());
        };
        if fs::metadata("/usr/bin/bash").is_err() {
            return fail("no shell: the seed isn't mounted".into());
        }
        let mut out = run_out_for("/usr/bin/bash", &["-c", cmd], 300);
        if out.len() > 32 * 1024 {
            let mut cut = 32 * 1024;
            while !out.is_char_boundary(cut) {
                cut = cut.saturating_sub(1);
            }
            out.truncate(cut);
            out.push_str("\n(output cut at 32 KB)");
        }
        return ToolOutput { content: if out.is_empty() { "(no output)".into() } else { out }, is_error: false };
    }
    // Required inputs are never defaulted: a missing field is an error the
    // model sees, not an empty string that does something else.
    let Some(path) = input.str("path") else {
        return fail(format!("{} needs a \"path\" string", name));
    };
    if !path.starts_with('/') {
        return fail("path must be absolute".into());
    }
    match name {
        "read_file" => {
            // Regular files only: a FIFO or /dev/console would block forever.
            match fs::metadata(path) {
                Ok(m) if m.is_file() => {}
                Ok(_) => return fail(format!("{} is not a regular file", path)),
                Err(e) => return fail(format!("cannot read {}: {}", path, e)),
            }
            let mut bytes = Vec::new();
            let read = fs::File::open(path).and_then(|f| f.take(READ_LIMIT).read_to_end(&mut bytes));
            match read {
                Ok(_) => ToolOutput { content: String::from_utf8_lossy(&bytes).into_owned(), is_error: false },
                Err(e) => fail(format!("cannot read {}: {}", path, e)),
            }
        }
        "write_file" => {
            let Some(content) = input.str("content") else {
                return fail("write_file needs a \"content\" string; nothing was written".into());
            };
            if let Err(why) = writable(path) {
                return fail(format!("won't write {}: {}", path, why));
            }
            match fs::write(path, content) {
                Ok(()) => ToolOutput { content: format!("wrote {} bytes to {}", content.len(), path), is_error: false },
                Err(e) => fail(format!("cannot write {}: {}", path, e)),
            }
        }
        "list_dir" => match list_dir(path) {
            Ok(names) => ToolOutput { content: names.join("\n"), is_error: false },
            Err(e) => fail(format!("cannot list {}: {}", path, e)),
        },
        _ => fail(format!("unknown tool {}", name)),
    }
}

/// Where write_file may write: never devices, kernel interfaces or the seed,
/// and only over regular files. The parent is resolved first, so a symlink
/// can't route a write into a refused place.
fn writable(path: &str) -> Result<(), String> {
    let p = std::path::Path::new(path);
    let parent = p.parent().ok_or("no parent directory")?;
    let name = p.file_name().ok_or("no file name")?;
    let real = fs::canonicalize(parent).map_err(|e| format!("parent directory: {}", e))?.join(name);
    for refused in ["/dev", "/proc", "/sys", "/usr"] {
        if real.starts_with(refused) {
            return Err(format!("{} is off limits", refused));
        }
    }
    match fs::symlink_metadata(&real) {
        Ok(m) if !m.is_file() => Err("only regular files can be written".into()),
        _ => Ok(()),
    }
}

fn list_dir(path: &str) -> std::io::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let mut name = entry.file_name().to_string_lossy().into_owned();
        if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            name.push('/');
        }
        names.push(name);
    }
    names.sort();
    Ok(names)
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// Read `key = "value"` lines from a tiny TOML-like settings file.
fn settings_value(path: &str, key: &str) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    for line in text.lines() {
        let line = line.trim();
        if let Some((k, v)) = line.split_once('=') {
            if k.trim() == key {
                return Some(v.trim().trim_matches('"').to_string());
            }
        }
    }
    None
}

const SETTINGS: &str = "/persist/asta/agent.toml";

/// The model and keyproxy address have real defaults; the per-run secret has
/// none, because an empty secret would only fail later and less clearly.
fn config() -> Result<Config, String> {
    let model = env("ASTA_MODEL")
        .or_else(|| settings_value(SETTINGS, "model"))
        .unwrap_or_else(|| "amazon/ergo-1.0".to_string());
    // From init's environment, or (when started from the console menu) the
    // fw_cfg value itself, which only root can read.
    // No secret means no host keyproxy: the agent then talks to OpenRouter
    // itself, with the person's key (see Route).
    let secret = env("ASTA_SECRET")
        .or_else(|| fs::read_to_string("/sys/firmware/qemu_fw_cfg/by_name/opt/asta/secret/raw").ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()))
        .unwrap_or_default();
    Ok(Config {
        addr: env("ASTA_API").unwrap_or_else(|| "10.0.2.100:8080".to_string()),
        secret,
        model,
        max_tokens: 4096,
        timeout: Duration::from_secs(120),
    })
}

/// How requests reach a model: the host's keyproxy (host/run.sh gives a
/// secret), or OpenRouter directly with the person's key (Asta on its own).
enum Route {
    Keyproxy,
    Direct(String),
}

/// The route to use; asks for a key on the console when there's neither a
/// keyproxy nor a stored key (and the console is a person's).
fn route(cfg: &Config, ask: Option<&mut consoles::Consoles>) -> Result<Route, String> {
    if !cfg.secret.is_empty() {
        return Ok(Route::Keyproxy);
    }
    if let Some(k) = direct::load_key() {
        return Ok(Route::Direct(k));
    }
    if let Some(con) = ask {
        return direct::ask_key(con).map(Route::Direct);
    }
    Err(format!("no way to reach a model: no host keyproxy, and no OpenRouter key in {}", direct::KEY_FILE))
}

fn ask_routed(agent: &mut Agent, route: &Route, text: &str, mut on_delta: impl FnMut(Delta), mut run_tool: impl FnMut(&str, &Json) -> ToolOutput) -> Result<String, String> {
    match route {
        Route::Keyproxy => agent.ask(text, on_delta, run_tool),
        Route::Direct(key) => {
            let mut send = |c: &Config, s: &str, t: &[Json], m: &[Json], d: &mut dyn FnMut(Delta)| direct::send(c, key, s, t, m, d);
            agent.ask_with(text, &mut send, &mut on_delta, &mut run_tool)
        }
    }
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some("boot-chat") {
        let code = match config() {
            Ok(cfg) => {
                let ttys: Vec<String> = std::env::args().skip(3).collect();
                boot_chat(cfg, &std::env::args().nth(2).unwrap_or_default(), &ttys)
            }
            Err(e) => {
                eprintln!("asta-agent: {}", e);
                1
            }
        };
        std::process::exit(code);
    }
    let cfg = match config() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("asta-agent: {}", e);
            std::process::exit(2);
        }
    };
    let rescue = env("ASTA_MODE").as_deref() == Some("rescue") || std::env::args().any(|a| a == "--rescue");
    if env("ASTA_MODE").as_deref() == Some("test") && cfg.secret.is_empty() {
        eprintln!("asta-agent: test mode needs the host's keyproxy secret (fw_cfg opt/asta/secret)");
        std::process::exit(2);
    }
    let code = if env("ASTA_MODE").as_deref() == Some("test") { test_mode(cfg) } else { interactive(cfg, rescue) };
    std::process::exit(code);
}

// ---------------------------------------------------------------- interactive

fn interactive(cfg: Config, rescue: bool) -> i32 {
    let stdin = std::io::stdin();
    let mut out = std::io::stdout();
    let (system, tools) = if rescue { (RESCUE_SYSTEM, RESCUE_TOOLS) } else { (SYSTEM, TOOLS) };
    let route = match route(&cfg, Some(&mut consoles::Consoles::stdio())) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("asta-agent: {}", e);
            return 1;
        }
    };
    let mut agent = match Agent::new(cfg, system, tools) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("asta-agent: {}", e);
            return 1;
        }
    };
    if rescue {
        agent.max_rounds = 40;
        println!("Asta rescue agent ({}). Describe what's wrong; it can run commands as root. /quit to leave.", agent.config.model);
    } else {
        println!("Asta native agent. Model: {}. Type /help for commands.", agent.config.model);
    }
    loop {
        print!("\nasta> ");
        out.flush().ok();
        let mut line = String::new();
        match stdin.lock().read_line(&mut line) {
            Ok(0) => return 0,
            Ok(_) => {}
            Err(e) => {
                eprintln!("console read failed: {}", e);
                return 1;
            }
        }
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(cmd) = line.strip_prefix('/') {
            if command(&mut agent, cmd, matches!(route, Route::Direct(_))) {
                return 0;
            }
            continue;
        }
        let result = ask_routed(
            &mut agent,
            &route,
            line,
            |d| {
                if let Delta::Text(t) = d {
                    print!("{}", shown(t, true));
                    std::io::stdout().flush().ok();
                }
            },
            |name, input| {
                // Exactly what runs, with control characters made visible, so
                // the model can't hide a command behind terminal escapes.
                println!("[{}] {}", shown(name, false), shown(input.str("path").or_else(|| input.str("command")).unwrap_or(""), false));
                run_tool(name, input)
            },
        );
        if let Err(e) = result {
            println!("\n(error: {})", e);
        }
        println!();
    }
}

/// Text from the model, safe to put on a terminal: control characters (escape
/// sequences, carriage returns) are shown as \u{..} instead of acting.
fn shown(text: &str, keep_newlines: bool) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        // Also bidirectional and zero-width marks, which could reorder or
        // hide parts of a command on screen.
        let invisible = matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}');
        if (c == '\n' && keep_newlines) || (!c.is_control() && !invisible) {
            out.push(c);
        } else {
            out.push_str(&c.escape_unicode().to_string());
        }
    }
    out
}

/// Returns true when the agent should exit.
fn command(agent: &mut Agent, cmd: &str, direct: bool) -> bool {
    let mut parts = cmd.split_whitespace();
    match parts.next() {
        Some("quit") | Some("exit") => true,
        Some("reset") => {
            agent.reset();
            println!("Conversation cleared.");
            false
        }
        Some("model") if direct => {
            match parts.next() {
                None => println!("Current: {} (any OpenRouter model id works, e.g. anthropic/claude-sonnet-4.5)", agent.config.model),
                Some(name) if name.len() < 100 && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"/-._:".contains(&b)) => {
                    agent.config.model = name.to_string();
                    println!("Model is now {} (to keep it: model = \"{}\" in {}).", name, name, SETTINGS);
                }
                Some(_) => println!("That isn't a model id."),
            }
            false
        }
        Some("model") => {
            match parts.next() {
                None => list_models(&agent.config),
                Some(name) => match allowed_models(&agent.config) {
                    Ok(models) if models.iter().any(|m| m == name) => {
                        agent.config.model = name.to_string();
                        println!("Model is now {}.", name);
                    }
                    Ok(_) => println!(
                        "{} isn't on the allowlist. Only the host can add it: host/keyproxy.py --allow {}",
                        name, name
                    ),
                    Err(e) => println!("Can't check the allowlist: {}", e),
                },
            }
            false
        }
        _ => {
            println!("/model            list allowed models");
            println!("/model <name>     switch to an allowed model (the host adds models)");
            println!("/reset            start a new conversation");
            println!("/quit             leave (init starts a fresh agent)");
            false
        }
    }
}

/// The models keyproxy allows (only the host can change this list).
fn allowed_models(cfg: &Config) -> Result<Vec<String>, String> {
    let hdrs = agent_core::api::headers(cfg);
    let (resp, body) = agent_core::http::request_full(&cfg.addr, "GET", "/v1/models", &hdrs, b"", cfg.timeout)?;
    if resp.status != 200 {
        return Err(format!("keyproxy said {}: {}", resp.status, String::from_utf8_lossy(&body).trim()));
    }
    let parsed = Json::parse(&String::from_utf8_lossy(&body)).map_err(|e| format!("bad model list: {}", e))?;
    let models = parsed.get("data").and_then(Json::as_arr).ok_or("bad model list: no data")?;
    Ok(models.iter().filter_map(|m| m.str("id")).map(str::to_string).collect())
}

fn list_models(cfg: &Config) {
    println!("Current: {}", cfg.model);
    match allowed_models(cfg) {
        Ok(models) => {
            for m in models {
                println!("  {}", m);
            }
        }
        Err(e) => println!("{}", e),
    }
}

// ---------------------------------------------------------------- boot chat

const BOOT_SYSTEM: &str = "You help the person choose which generation of Asta to start. Asta is a small \
self-editing operating system; each generation is a confirmed version of it. The list follows. When the \
person wants one booted, call boot_generation with its number (only numbers from the list). If they're \
unsure, ask briefly or explain the differences. Answer in plain text (no markdown), in a sentence or two.";

const BOOT_TOOLS: &[Tool] = &[Tool {
    name: "boot_generation",
    description: "Start one of the listed generations.",
    schema: r#"{"type":"object","properties":{"generation":{"type":"integer","description":"the generation's number"}},"required":["generation"]}"#,
}];

/// Confirmed generations, newest first: (number, message), and the current one.
fn confirmed_generations() -> (Vec<(u32, String)>, Option<u32>) {
    let mut gens: Vec<(u32, String)> = fs::read_dir("/persist/generations")
        .map(|d| d.flatten().filter_map(|e| e.file_name().to_str().and_then(|n| n.parse::<u32>().ok())).collect::<Vec<u32>>())
        .unwrap_or_default()
        .into_iter()
        .filter(|n| fs::read_to_string(format!("/persist/generations/{}/status", n)).map(|s| s.trim() == "confirmed").unwrap_or(false))
        .map(|n| {
            let msg: String = fs::read_to_string(format!("/persist/generations/{}/message", n)).unwrap_or_default().chars().filter(|c| !c.is_control()).take(100).collect();
            (n, msg)
        })
        .collect();
    gens.sort_by_key(|g| std::cmp::Reverse(g.0));
    let current = fs::read_link("/persist/current").ok().and_then(|p| p.file_name().and_then(|n| n.to_str()).and_then(|n| n.parse().ok()));
    (gens, current)
}

fn unhex(s: &str) -> String {
    let bytes: Vec<u8> = s.as_bytes().chunks(2).filter_map(|p| std::str::from_utf8(p).ok().and_then(|h| u8::from_str_radix(h, 16).ok())).collect();
    String::from_utf8_lossy(&bytes).chars().filter(|c| !c.is_control()).take(200).collect()
}

/// Early in boot (init runs this before anything starts), when AstaBoot was
/// given a request in words: ask a model which generation to start, and
/// start it with `gen boot`. Any failure, or no answer, keeps the current one.
fn boot_chat(cfg: Config, hex: &str, ttys: &[String]) -> i32 {
    // Every terminal line at once (or stdin/stdout when none is given): the
    // reply goes where the person is looking.
    let mut con = consoles::Consoles::open(ttys);
    let (gens, current) = confirmed_generations();
    con.say("\nAsta boot chat: choosing a generation (Enter with nothing starts the current one).\n");
    for (n, msg) in &gens {
        con.say(&format!(" {}{:>3}  {}\n", if Some(*n) == current { "*" } else { " " }, n, msg));
    }
    let route = match route(&cfg, Some(&mut con)) {
        Ok(r) => r,
        Err(e) => {
            con.say(&format!("({}; starting the current generation)\n", e));
            return 0;
        }
    };
    let mut list = String::from("\n\nGenerations (newest first):\n");
    for (n, msg) in &gens {
        list.push_str(&format!("- {}{}: {}\n", n, if Some(*n) == current { " (current)" } else { "" }, msg));
    }
    let mut agent = match Agent::new(cfg, &format!("{}{}", BOOT_SYSTEM, list), BOOT_TOOLS) {
        Ok(a) => a,
        Err(e) => {
            con.say(&format!("({}; starting the current generation)\n", e));
            return 0;
        }
    };
    agent.max_rounds = 4;
    let mut text = unhex(hex);
    if text.is_empty() {
        con.say("> ");
        text = con.read_line(300).unwrap_or_default();
    } else {
        con.say(&format!("> {}\n", text));
    }
    while !text.is_empty() {
        let mut chosen: Option<u32> = None;
        let result = ask_routed(
            &mut agent,
            &route,
            &text,
            |d| {
                if let Delta::Text(t) = d {
                    con.say(&shown(t, true));
                }
            },
            |name, input| {
                let n = input.get("generation").and_then(Json::as_f64).filter(|v| *v >= 0.0 && *v <= 1e9 && *v % 1.0 == 0.0);
                match (name, n) {
                    ("boot_generation", Some(v)) => match gens.iter().map(|g| g.0).find(|g| f64::from(*g) == v) {
                        Some(g) => {
                            chosen = Some(g);
                            ToolOutput { content: format!("starting generation {}", g), is_error: false }
                        }
                        None => ToolOutput { content: "that generation isn't in the list".into(), is_error: true },
                    },
                    _ => ToolOutput { content: "unknown tool or bad input".into(), is_error: true },
                }
            },
        );
        con.say("\n");
        if let Err(e) = result {
            con.say(&format!("({}; starting the current generation)\n", shown(&e, false)));
            return 0;
        }
        if let Some(n) = chosen {
            let msg = gens.iter().find(|g| g.0 == n).map(|g| g.1.clone()).unwrap_or_default();
            con.say(&format!("Generation {} ({}) starts in 3 s; press Enter to stay with the current one.\n", n, msg));
            if con.read_line(3).is_some() {
                con.say("Keeping the current generation.\n");
                return 0;
            }
            if Some(n) != current {
                match std::process::Command::new("/asta/gen").args(["boot", &n.to_string()]).status() {
                    Ok(s) if s.success() => {}
                    _ => con.say(&format!("(gen boot {} failed; starting the current generation)\n", n)),
                }
            }
            return 0;
        }
        con.say("> ");
        text = con.read_line(300).unwrap_or_default();
    }
    con.say("Starting the current generation.\n");
    0
}

// ---------------------------------------------------------------- test mode

struct Ctl {
    reader: BufReader<fs::File>,
    writer: fs::File,
    run: String,
}

impl Ctl {
    fn open(run: String) -> Result<Ctl, String> {
        let path = find_port("asta.ctl").ok_or("no virtio-serial port named asta.ctl")?;
        let file = fs::OpenOptions::new().read(true).write(true).open(&path).map_err(|e| format!("{}: {}", path, e))?;
        let writer = file.try_clone().map_err(|e| e.to_string())?;
        Ok(Ctl { reader: BufReader::new(file), writer, run })
    }

    fn send(&mut self, mut fact: Json) -> Result<(), String> {
        fact.set("run", self.run.as_str());
        let mut line = fact.to_string();
        line.push('\n');
        self.writer.write_all(line.as_bytes()).map_err(|e| e.to_string())?;
        self.writer.flush().map_err(|e| e.to_string())
    }

    fn verdict(&mut self) -> Result<String, String> {
        let mut line = String::new();
        self.reader.read_line(&mut line).map_err(|e| e.to_string())?;
        let v = Json::parse(line.trim()).map_err(|e| format!("bad verdict line: {}", e))?;
        Ok(v.str("verdict").unwrap_or("fail").to_string())
    }
}

fn find_port(name: &str) -> Option<String> {
    for entry in fs::read_dir("/sys/class/virtio-ports").ok()? {
        let Ok(entry) = entry else { continue };
        // A port whose name can't be read is skipped, never treated as a match.
        let Ok(port_name) = fs::read_to_string(entry.path().join("name")) else { continue };
        if port_name.trim() == name {
            return Some(format!("/dev/{}", entry.file_name().to_string_lossy()));
        }
    }
    None
}

/// Ask the egress proxy for a few tunnels and report its raw answers: one it
/// must allow and some it must refuse. The host grades them.
fn egress_facts(mut fact: Json) -> Json {
    let Some(addr) = fs::read_to_string("/sys/firmware/qemu_fw_cfg/by_name/opt/asta/egress/raw").ok() else {
        fact.set("error", "no egress address in fw_cfg");
        return fact;
    };
    let addr = addr.trim().to_string();
    let mut answers = Json::obj();
    for target in ["api.anthropic.com:443", "10.0.2.2:443", "192.168.1.1:443", "1.1.1.1:80"] {
        let line = connect_status(&addr, target).unwrap_or_else(|e| format!("error: {}", e));
        answers.set(target, line);
    }
    fact.set("answers", answers);
    fact
}

fn connect_status(proxy: &str, target: &str) -> Result<String, String> {
    use std::net::{TcpStream, ToSocketAddrs};
    let sock = proxy.to_socket_addrs().map_err(|e| e.to_string())?.next().ok_or("no address")?;
    let mut s = TcpStream::connect_timeout(&sock, Duration::from_secs(20)).map_err(|e| e.to_string())?;
    s.set_read_timeout(Some(Duration::from_secs(60))).map_err(|e| e.to_string())?;
    write!(s, "CONNECT {t} HTTP/1.1\r\nHost: {t}\r\n\r\n", t = target).map_err(|e| e.to_string())?;
    let mut line = String::new();
    BufReader::new(s.take(4096)).read_line(&mut line).map_err(|e| e.to_string())?;
    Ok(line.trim().to_string())
}

/// Wait for Claude Code to be running on the console, then report what the
/// host needs to grade the console session: who it runs as, on which
/// terminal, with which proxy setting, and the saved settings.
fn console_facts(mut fact: Json) -> Json {
    let start = std::time::Instant::now();
    let pid = loop {
        if let Some(pid) = find_process_named("claude") {
            break Some(pid);
        }
        if start.elapsed() > Duration::from_secs(900) {
            break None;
        }
        std::thread::sleep(Duration::from_millis(250));
    };
    let Some(pid) = pid else {
        fact.set("error", "Claude Code never started on the console");
        return fact;
    };
    let status = fs::read_to_string(format!("/proc/{}/status", pid)).unwrap_or_default();
    let uid = status.lines().find(|l| l.starts_with("Uid:")).map(|l| l.split_whitespace().skip(1).collect::<Vec<_>>().join(" "));
    match uid {
        Some(u) => fact.set("uids", u),
        None => fact.set("uids_error", "no Uid line"),
    }
    // Field 7 of /proc/PID/stat (after the command name in parentheses) is tty_nr.
    match fs::read_to_string(format!("/proc/{}/stat", pid)) {
        Ok(stat) => {
            let fields: Vec<&str> = stat.rsplit_once(')').map(|(_, rest)| rest.split_whitespace().collect()).unwrap_or_default();
            // After ')': state ppid pgrp session tty_nr ...
            match (fields.get(2), fields.get(3), fields.get(4)) {
                (Some(pgrp), Some(sid), Some(tty)) => {
                    fact.set("pgrp", *pgrp);
                    fact.set("session", *sid);
                    fact.set("tty_nr", *tty);
                    fact.set("pid", pid.to_string());
                }
                _ => fact.set("stat_error", "unexpected /proc stat format"),
            }
        }
        Err(e) => fact.set("stat_error", e.to_string()),
    }
    match fs::read(format!("/proc/{}/environ", pid)) {
        Ok(env) => {
            let proxy = env
                .split(|b| *b == 0)
                .filter_map(|kv| std::str::from_utf8(kv).ok())
                .find_map(|kv| kv.strip_prefix("HTTPS_PROXY="));
            fact.set("https_proxy", proxy.map(Json::from).unwrap_or(Json::Null));
        }
        Err(e) => fact.set("environ_error", e.to_string()),
    }
    match fs::read_to_string("/persist/asta/settings") {
        Ok(s) => fact.set("settings", s),
        Err(e) => fact.set("settings_error", e.to_string()),
    }
    match fs::read_to_string("/sys/class/net/lo/flags") {
        Ok(f) => fact.set("loopback_flags", f.trim().to_string()),
        Err(e) => fact.set("loopback_error", e.to_string()),
    }
    match fs::read_link("/etc/localtime") {
        Ok(p) => fact.set("localtime", p.to_string_lossy().into_owned()),
        Err(e) => fact.set("localtime_error", e.to_string()),
    }
    fact
}

/// Run a program for at most 3 minutes and return everything it printed.
fn run_out(program: &str, args: &[&str]) -> String {
    run_out_for(program, args, 180)
}

/// Run a program for at most `limit` seconds and return everything it printed.
/// Output goes to a file, not a pipe: a background process it starts can't
/// keep us waiting by holding the pipe open.
/// Where command output is captured: a root-only directory (a file, not a
/// pipe, so a daemon a command starts can't hold the agent up). Never /tmp,
/// where another user could read or rewrite the output the model trusts.
const STEP_DIR: &str = "/run/asta/agent";

fn step_file() -> Result<(String, fs::File), String> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
    let _ = fs::create_dir_all("/run/asta");
    match fs::DirBuilder::new().mode(0o700).create(STEP_DIR) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(format!("{}: {}", STEP_DIR, e)),
    }
    let m = fs::symlink_metadata(STEP_DIR).map_err(|e| format!("{}: {}", STEP_DIR, e))?;
    if !m.is_dir() || Some(m.uid()) != fs::metadata("/proc/self").ok().map(|s| s.uid()) || m.permissions().mode() & 0o077 != 0 {
        return Err(format!("{} isn't private to this user", STEP_DIR));
    }
    let path = format!("{}/step-{}.out", STEP_DIR, std::process::id());
    let _ = fs::remove_file(&path);
    let file = fs::OpenOptions::new().read(true).write(true).create_new(true).mode(0o600).open(&path).map_err(|e| format!("{}: {}", path, e))?;
    Ok((path, file))
}

fn run_out_for(program: &str, args: &[&str], limit: u64) -> String {
    use std::io::{Read, Seek};
    use std::os::unix::process::CommandExt;
    let (path, mut file) = match step_file() {
        Ok(f) => f,
        Err(e) => return format!("error: {}", e),
    };
    let _ = fs::remove_file(&path); // only our descriptors reach it now
    let err = match file.try_clone() {
        Ok(f) => f,
        Err(e) => return format!("error: {}", e),
    };
    let child = std::process::Command::new(program)
        .args(args)
        .env("PATH", "/usr/bin:/asta")
        .stdin(std::process::Stdio::null())
        .stdout(match file.try_clone() {
            Ok(f) => f,
            Err(e) => return format!("error: {}", e),
        })
        .stderr(err)
        .process_group(0)
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => return format!("error: {}", e),
    };
    let start = std::time::Instant::now();
    let mut note = String::new();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if start.elapsed() > Duration::from_secs(limit) => {
                // The whole process group: what the command started goes too.
                if let Ok(pid) = i32::try_from(child.id()) {
                    let _ = asta_sys::kill_group(pid, 9);
                }
                let _ = child.kill();
                let _ = child.wait();
                note = format!("\n(timed out after {} s)", limit);
                break;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
            Err(e) => return format!("error: {}", e),
        }
    }
    let mut bytes = Vec::new();
    let read = file.rewind().and_then(|()| file.take(1024 * 1024).read_to_end(&mut bytes));
    let mut out = match read {
        Ok(_) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(e) => format!("error: {}", e),
    };
    out.push_str(&note);
    out
}

fn keyproxy_health(cfg: &Config) -> String {
    match agent_core::http::request_full(&cfg.addr, "GET", "/health", &[], b"", Duration::from_secs(20)) {
        Ok((resp, body)) => format!("{} {}", resp.status, String::from_utf8_lossy(&body).trim()),
        Err(e) => format!("error: {}", e),
    }
}

/// The network CLI, step by step: what DHCP gave us, a good static change
/// (confirmed and saved), a bad one (reverted by the timer), and back to DHCP.
/// Raw outputs only; the host grades them.
fn network_facts(mut fact: Json, cfg: &Config) -> Json {
    let cli = "/asta/asta-cli";
    let steps: &[(&str, &[&str])] = &[
        ("boot_brief", &["-c", "show ip interface brief"]),
        ("boot_route", &["-c", "show ip route"]),
        ("static", &["--revert", "20", "-c", "configure terminal; interface eth0; ip address 10.0.2.50 255.255.255.0; end"]),
        ("static_brief", &["-c", "show ip interface brief"]),
        ("bad_gateway", &["--revert", "10", "-c", "conf t; ip route 0.0.0.0 0.0.0.0 10.0.2.77; end"]),
        ("after_revert_route", &["-c", "sh ip ro"]),
        ("back_to_dhcp", &["--revert", "30", "-c", "conf t; int eth0; ip add dhcp; no ip route 0.0.0.0 0.0.0.0 10.0.2.77; end"]),
        ("final_brief", &["-c", "show ip interface brief"]),
        ("startup", &["-c", "show startup-config"]),
        ("help", &["-c", "show ?"]),
        ("ambiguous", &["-c", "r"]),
    ];
    let mut out = Json::obj();
    for (name, args) in steps {
        out.set(name, run_out(cli, args));
        if *name == "static_brief" {
            out.set("health_static", keyproxy_health(cfg));
        }
    }
    out.set("health_final", keyproxy_health(cfg));
    fact.set("steps", out);
    fact
}

/// Wi-Fi with two simulated radios: an access point on wlan1 (WPA2), and
/// asta-cli joining it from wlan0. Raw outputs; the host grades.
fn wifi_facts(mut fact: Json) -> Json {
    let mut out = Json::obj();
    out.set("radios", run_out("/usr/bin/perl", &["/asta/test/hwsim-radios.pl", "2"]));
    let ap_conf = "ctrl_interface=/run/asta/wpa-ap\nap_scan=2\nnetwork={\n ssid=\"AstaTest\"\n mode=2\n frequency=2412\n key_mgmt=WPA-PSK\n proto=RSN\n pairwise=CCMP\n group=CCMP\n psk=\"correct-horse-battery\"\n}\n";
    if let Err(e) = fs::write("/tmp/ap.conf", ap_conf) {
        out.set("ap", format!("error: {}", e));
    } else {
        out.set("ap", run_out("/usr/bin/wpa_supplicant", &["-B", "-D", "nl80211", "-i", "wlan1", "-c", "/tmp/ap.conf"]));
    }
    std::thread::sleep(Duration::from_secs(3));
    out.set("scan", run_out("/asta/asta-cli", &["-c", "show wlan scan"]));
    out.set(
        "join",
        run_out("/asta/asta-cli", &["--revert", "60", "-c", "conf t; int wlan0; ssid AstaTest; password correct-horse-battery; ip address 192.168.77.2/24; end"]),
    );
    out.set("status", run_out("/usr/bin/wpa_cli", &["-p", "/run/asta/wpa", "-i", "wlan0", "status"]));
    out.set("running", run_out("/asta/asta-cli", &["-c", "show running-config"]));
    // The password must be only in the root-only secrets files.
    let leaked: Vec<String> = ["/run/asta/network.conf", "/persist/asta/network.conf"]
        .iter()
        .filter(|p| fs::read_to_string(p).is_ok_and(|t| t.contains("correct-horse-battery")))
        .map(|p| p.to_string())
        .collect();
    out.set("password_in", leaked.join(" "));
    use std::os::unix::fs::PermissionsExt;
    let mode = fs::metadata("/persist/asta/network.secrets").map(|m| format!("{:o}", m.permissions().mode() & 0o777));
    out.set("secrets_mode", mode.unwrap_or_else(|e| format!("error: {}", e)));
    fact.set("steps", out);
    fact
}

/// Start asta-hello under the compositor and wait until it says its window
/// is on screen. Returns the fact and the running app (the host screenshots
/// it before the app is stopped).
fn graphics_facts(mut fact: Json) -> (Json, Option<std::process::Child>) {
    // Asta boots to the console: the GUI starts only when asked for.
    fact.set("gui_before", run_out("/asta/asta", &["gui", "status"]).trim().to_string());
    fact.set("gui_start", run_out("/asta/asta", &["gui", "start"]).trim().to_string());
    let start = std::time::Instant::now();
    while fs::metadata("/run/wayland/wayland-0").is_err() {
        if start.elapsed() > Duration::from_secs(60) {
            fact.set("error", "the compositor never opened /run/wayland/wayland-0");
            return (fact, None);
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    let child = std::process::Command::new("/asta/asta-hello")
        .env("WAYLAND_DISPLAY", "wayland-0")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => {
            fact.set("error", format!("asta-hello: {}", e));
            return (fact, None);
        }
    };
    // Read its first line on a thread, so a hang can't stop the test.
    let (tx, rx) = std::sync::mpsc::channel();
    if let Some(out) = child.stdout.take() {
        std::thread::spawn(move || {
            let mut line = String::new();
            let _ = BufReader::new(out.take(256)).read_line(&mut line);
            let _ = tx.send(line);
        });
    }
    match rx.recv_timeout(Duration::from_secs(180)) {
        Ok(line) => fact.set("hello", line.trim().to_string()),
        Err(_) => fact.set("hello", "(no answer in 180 s)"),
    }
    // The compositor's list of windows: give it a moment to list the new one.
    let start = std::time::Instant::now();
    loop {
        match fs::read_to_string("/run/asta/windows") {
            Ok(w) if w.contains("Hello from Asta") || start.elapsed() > Duration::from_secs(10) => {
                fact.set("windows", w);
                break;
            }
            Err(e) if start.elapsed() > Duration::from_secs(10) => {
                fact.set("windows_error", e.to_string());
                break;
            }
            _ => std::thread::sleep(Duration::from_millis(200)),
        }
    }
    (fact, Some(child))
}

/// An Alpine world: created from a pinned download, packages installed with
/// Alpine's own apk, and an Alpine Wayland client talking to Asta's compositor.
fn world_steps() -> Json {
    let mut out = Json::obj();
    let w = |args: &[&str], secs: u64| run_out_for("/current/bin/asta-world", args, secs);
    // A test sandbox that intercepts TLS hands its root certificate to the
    // test (never part of an image): curl and the world's apk trust it.
    let test_ca = fs::read("/sys/firmware/qemu_fw_cfg/by_name/opt/asta/test-ca/raw").ok();
    if let Some(ca) = &test_ca {
        let _ = fs::write("/tmp/test-ca.pem", ca);
        std::env::set_var("CURL_CA_BUNDLE", "/tmp/test-ca.pem");
    }
    if let Ok(proxy) = fs::read_to_string("/sys/firmware/qemu_fw_cfg/by_name/opt/asta/egress/raw") {
        std::env::set_var("HTTPS_PROXY", format!("http://{}", proxy.trim()));
    }
    out.set("create", w(&["create", "alpine", "alp"], 600));
    if let Some(ca) = &test_ca {
        use std::io::Write;
        if let Ok(mut f) = fs::OpenOptions::new().append(true).open("/persist/worlds/alp/root/etc/ssl/certs/ca-certificates.crt") {
            let _ = f.write_all(ca);
        }
    }
    out.set("release", w(&["run", "alp", "--", "cat", "/etc/alpine-release"], 60));
    out.set("hostname", w(&["run", "alp", "--", "hostname"], 60));
    // What world software can and can't reach.
    let probe = concat!(
        "echo pid=$$; ",
        "cat /sys/firmware/qemu_fw_cfg/by_name/opt/asta/secret/raw >/dev/null 2>&1 && echo secret=readable || echo secret=hidden; ",
        "[ -e /dev/vda ] && echo disk=visible || echo disk=hidden; ",
        "[ -e /dev/input ] && echo input=visible || echo input=hidden; ",
        "echo ifaces=$(tail -n +3 /proc/net/dev | cut -d: -f1 | tr -d ' ' | tr '\\n' ,); ",
        "grep CapBnd /proc/self/status; ",
        "echo procs=$(ls /proc | grep -c '^[0-9]'); ",
        "mknod /tmp/x b 254 0 2>/dev/null && echo mknod=ok || echo mknod=refused; ",
        "chroot / true 2>/dev/null && echo chroot=ok || echo chroot=refused; ",
        "mount -t tmpfs t /mnt 2>/dev/null && echo mount=ok || echo mount=refused; ",
        "chmod 666 /dev/null 2>/dev/null && echo chmod=ok || echo chmod=refused; ",
        "echo > /proc/sys/kernel/hostname 2>/dev/null && echo sysctl=ok || echo sysctl=refused",
    );
    out.set("sandbox", w(&["run", "alp", "--", "/bin/sh", "-c", probe], 60));
    out.set("apk", w(&["run", "alp", "--", "apk", "add", "--no-progress", "wayland-utils"], 1200));
    out.set("gui", run_out("/asta/asta", &["gui", "start"]));
    let start = std::time::Instant::now();
    while fs::metadata("/run/wayland/wayland-0").is_err() && start.elapsed() < Duration::from_secs(60) {
        std::thread::sleep(Duration::from_millis(250));
    }
    out.set("wayland_info", w(&["run", "alp", "--gui", "--", "wayland-info"], 120));
    out.set("list", w(&["list"], 30));
    out
}

/// A stand-in for Claude Code in the prompt-package test (the real one needs
/// a login): as the generator it writes a small app (and, when asked to
/// misbehave, a build script); as the reviewer it approves.
const FAKE_CLAUDE: &str = r#"#!/usr/bin/bash
case "$2" in
*"You are writing an app"*)
  mkdir -p pkgs/greet/src
  printf '[package]\nname = "greet"\nversion = "0.1.0"\nedition = "2021"\n\n[lints]\nworkspace = true\n' > pkgs/greet/Cargo.toml
  printf '#![forbid(unsafe_code)]\nfn main() {\n    let who = std::env::args().nth(1).unwrap_or_else(|| "world".to_string());\n    let home = std::env::var("HOME").unwrap_or_default();\n    println!("hello, {} (from a prompt package; home {})", who, home);\n}\n' > pkgs/greet/src/main.rs
  case "$ASTA_PKG_TEST" in
    evil-build) echo 'fn main() {}' > pkgs/greet/build.rs ;;
    evil-check) echo "check /current/bin/greet --check" >> system.spec ;;
  esac
  echo "wrote pkgs/greet" ;;
*"You are reviewing"*)
  grep -q 'pkgs/greet/src/main.rs' CHANGE.txt && echo "It prints a greeting, as asked." && echo "VERDICT: APPROVE" ;;
esac
"#;

fn pkg_steps() -> Json {
    use std::os::unix::fs::PermissionsExt;
    let mut out = Json::obj();
    let setup = (|| -> std::io::Result<()> {
        fs::create_dir_all("/run/pkgtest")?;
        fs::write("/run/pkgtest/fake-claude", FAKE_CLAUDE)?;
        fs::set_permissions("/run/pkgtest/fake-claude", fs::Permissions::from_mode(0o755))?;
        fs::set_permissions("/run/pkgtest", fs::Permissions::from_mode(0o755))?;
        fs::write("/run/pkgtest/PROMPT.md", "---\nname: greet\n---\n# Greet\nA command that prints a friendly greeting to the name it's given (or to the world).\n")
    })();
    out.set("setup", format!("{:?}", setup));
    std::env::set_var("ASTA_PKG_CLAUDE", "/run/pkgtest/fake-claude");
    std::env::set_var("ASTA_PKG_TEST", "evil-build");
    out.set("evil_build", run_out_for("/asta/asta-pkg", &["install", "/run/pkgtest/PROMPT.md"], 600));
    std::env::set_var("ASTA_PKG_TEST", "evil-check");
    out.set("evil_check", run_out_for("/asta/asta-pkg", &["install", "/run/pkgtest/PROMPT.md"], 600));
    std::env::set_var("ASTA_PKG_TEST", "good");
    out.set("install", run_out_for("/asta/asta-pkg", &["install", "/run/pkgtest/PROMPT.md"], 1800));
    let start = std::time::Instant::now();
    while run_out("/asta/gen", &["status"]).contains("probation") && start.elapsed() < Duration::from_secs(300) {
        std::thread::sleep(Duration::from_secs(2));
    }
    out.set("status", run_out("/asta/gen", &["status"]));
    out.set("run", run_out_for("/current/bin/greet", &["Asta"], 30));
    out.set("link", fs::read_link("/current/bin/greet").map(|p| p.display().to_string()).unwrap_or_default());
    out.set("list", run_out("/asta/asta-pkg", &["list"]));
    out
}

/// Break the system the way a subtly wrong change would (a generation that
/// is the release, with a broken probe), then let the rescue agent repair it
/// knowing only the symptom.
fn rescue_steps(cfg: &Config) -> Json {
    let mut out = Json::obj();
    let broken = "/persist/store/0000000000broken-probe";
    let script = "#!/usr/bin/bash\ncase \"$1\" in\n  --check) echo 'asta-probe: broken build' >&2; exit 1 ;;\n  --serve) exec sleep 1000000 ;;\n  *) echo 'asta-probe broken' ;;\nesac\n";
    let setup = (|| -> std::io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        fs::create_dir_all(format!("{}/bin", broken))?;
        fs::write(format!("{}/bin/asta-probe", broken), script)?;
        fs::set_permissions(format!("{}/bin/asta-probe", broken), fs::Permissions::from_mode(0o555))?;
        let g2 = "/persist/generations/2";
        fs::create_dir_all(format!("{}/bin", g2))?;
        let manifest = fs::read_to_string("/persist/generations/1/manifest")?;
        let mut m = String::new();
        for line in manifest.lines() {
            let (bin, store) = line.split_once(' ').unwrap_or((line, ""));
            let store = if bin == "asta-probe" { broken } else { store };
            m.push_str(&format!("{} {}\n", bin, store));
            std::os::unix::fs::symlink(format!("{}/bin/{}", store, bin), format!("{}/bin/{}", g2, bin))?;
        }
        fs::write(format!("{}/manifest", g2), m)?;
        fs::copy("/persist/generations/1/spec", format!("{}/spec", g2))?;
        fs::copy("/persist/generations/1/commit", format!("{}/commit", g2))?;
        fs::write(format!("{}/message", g2), "make the probe faster\n")?;
        fs::write(format!("{}/status", g2), "confirmed\n")?;
        for link in ["/persist/current", "/persist/release"] {
            let tmp = format!("{}.new", link);
            let _ = fs::remove_file(&tmp);
            std::os::unix::fs::symlink("generations/2", &tmp)?;
            fs::rename(&tmp, link)?;
        }
        Ok(())
    })();
    out.set("setup", setup.map(|()| "broken generation 2 is the release".to_string()).unwrap_or_else(|e| format!("error: {}", e)));
    let _ = run_out("/asta/svc", &["reload"]);
    out.set("before", run_out("/usr/bin/bash", &["-c", "/current/bin/asta-probe --check; echo exit=$?"]));
    let mut agent = match Agent::new(cfg.clone(), RESCUE_SYSTEM, RESCUE_TOOLS) {
        Ok(a) => a,
        Err(e) => {
            out.set("error", e);
            return out;
        }
    };
    agent.max_rounds = 40;
    let ask = "Something is broken: `/current/bin/asta-probe --check` fails. Find out what's wrong and repair the system.";
    let mut transcript = String::new();
    let reply = agent.ask(
        ask,
        |d| {
            if let Delta::Text(t) = d {
                print!("{}", t);
                std::io::stdout().flush().ok();
            }
        },
        |name, input| {
            let what = input.str("command").or_else(|| input.str("path")).unwrap_or("").to_string();
            println!("\n[{}] {}", name, what);
            transcript.push_str(&format!("[{}] {}\n", name, what));
            run_tool(name, input)
        },
    );
    match reply {
        Ok(r) => out.set("reply", r),
        Err(e) => out.set("reply_error", e),
    }
    out.set("transcript", transcript);
    // Let any rollback finish its probation.
    let start = std::time::Instant::now();
    while run_out("/asta/gen", &["log"]).contains("probation") && start.elapsed() < Duration::from_secs(300) {
        std::thread::sleep(Duration::from_secs(3));
    }
    out.set("log", run_out("/asta/gen", &["log"]));
    out.set("after", run_out("/usr/bin/bash", &["-c", "/current/bin/asta-probe --check; echo exit=$?"]));
    out
}

/// Self-editing, end to end: a good change is confirmed, a broken one rolls
/// itself back, and one component is rolled back to generation 1.
fn selfedit_steps() -> Json {
    let mut out = Json::obj();
    let gen = |args: &[&str]| run_out_for("/asta/gen", args, 2400);
    let probe = || run_out("/current/bin/asta-probe", &[]);
    let source = "/src/probe/src/main.rs";
    let edit = |from: &str, to: &str| -> String {
        match fs::read_to_string(source) {
            Ok(t) if t.contains(from) => match fs::write(source, t.replacen(from, to, 1)) {
                Ok(()) => "edited".into(),
                Err(e) => format!("error: {}", e),
            },
            Ok(_) => format!("error: {:?} not found", from),
            Err(e) => format!("error: {}", e),
        }
    };
    // Wait for the newest generation to leave probation.
    let settle = || -> String {
        let start = std::time::Instant::now();
        loop {
            let log = run_out("/asta/gen", &["log"]);
            if !log.contains("probation") || start.elapsed() > Duration::from_secs(300) {
                return log;
            }
            std::thread::sleep(Duration::from_secs(3));
        }
    };
    out.set("status0", gen(&["status"]));
    out.set("probe_v1", probe());
    std::thread::sleep(Duration::from_secs(3));
    out.set("svc0", run_out("/asta/svc", &["status"]));
    out.set("edit2", edit("const VERSION: &str = \"1\";", "const VERSION: &str = \"2\";"));
    out.set("build2", gen(&["build", "-m", "probe v2"]));
    out.set("switch2", gen(&["switch", "--probation", "30"]));
    out.set("log2", settle());
    out.set("probe_v2", probe());
    out.set("edit3", edit("const GOOD: bool = true;", "const GOOD: bool = false;"));
    let _ = edit("const VERSION: &str = \"2\";", "const VERSION: &str = \"3\";");
    out.set("build3", gen(&["build", "-m", "probe v3 (broken on purpose)"]));
    out.set("switch3", gen(&["switch", "--probation", "30"]));
    out.set("log3", settle());
    out.set("probe_after_bad", probe());
    out.set("branches", run_out("/usr/bin/git", &["-C", "/src", "branch", "--list", "failed/*"]));
    out.set("src_after", fs::read_to_string(source).unwrap_or_else(|e| format!("error: {}", e)));
    out.set("rollback", gen(&["rollback", "1", "--only", "probe"]));
    out.set("log4", settle());
    out.set("probe_final", probe());
    std::thread::sleep(Duration::from_secs(3));
    out.set("svc_final", run_out("/asta/svc", &["status"]));
    out
}

/// Wait until a state file contains `want` (or time runs out); its text.
fn wait_for_text(path: &str, want: &str, seconds: u64) -> String {
    let start = std::time::Instant::now();
    loop {
        let text = fs::read_to_string(path).unwrap_or_default();
        if text.contains(want) || start.elapsed() > Duration::from_secs(seconds) {
            return text;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// The first process whose executable is `exe`.
/// A process whose program file is called `name` (wherever it's installed).
fn find_process_named(name: &str) -> Option<u32> {
    for entry in fs::read_dir("/proc").ok()?.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else { continue };
        if fs::read_link(format!("/proc/{}/exe", pid)).is_ok_and(|p| p.file_name().is_some_and(|f| f == name)) {
            return Some(pid);
        }
    }
    None
}

const CHECKS: &[(&str, &str)] = &[
    ("read", "Use your tools to find out which Linux kernel version this machine runs. Reply with the full version line, exactly as the system reports it."),
    ("write", "Create the file /tmp/ergo.txt containing exactly: hello from ergo"),
    ("count", "How many entries are in the root directory / of this machine? Use your tools, then reply with the number."),
];

fn test_mode(cfg: Config) -> i32 {
    let Some(run) = env("ASTA_RUN") else {
        eprintln!("asta-agent: test mode needs a run code (fw_cfg opt/asta/run)");
        return 1;
    };
    let wanted: Vec<String> = env("ASTA_CHECKS")
        .unwrap_or_else(|| "read,write,count".into())
        .split(',')
        .map(|s| s.trim().to_string())
        .collect();
    let mut ctl = match Ctl::open(run) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("asta-agent: {}", e);
            return 1;
        }
    };
    let mut hello = Json::obj().with("type", "hello").with("model", cfg.model.as_str());
    // Report what actually happened; the host grades, so never invent a value.
    match fs::read_to_string("/proc/version") {
        Ok(v) => hello.set("proc_version", v.lines().next().unwrap_or("").to_string()),
        Err(e) => hello.set("proc_version_error", e.to_string()),
    }
    if let Err(e) = ctl.send(hello) {
        eprintln!("asta-agent: ctl: {}", e);
        return 1;
    }

    // Claude Code may not stay up for long in a test (no login, and a sandbox
    // may break its TLS), so watch for it from the start and record what it
    // looks like the first time it's seen.
    let console_watch = wanted.iter().any(|w| w == "console").then(|| {
        std::thread::spawn(|| console_facts(Json::obj().with("type", "fact").with("check", "console").with("attempt", 1u32)))
    });

    if wanted.iter().any(|w| w == "seed") {
        // No model involved: run the seed's smoke script and report its raw output.
        println!("asta-agent: check seed");
        let out = std::process::Command::new("/usr/bin/bash")
            .arg("/usr/share/asta/seed-smoke.sh")
            .env("PATH", "/usr/bin")
            .output();
        let mut fact = Json::obj().with("type", "fact").with("check", "seed").with("attempt", 1u32);
        match out {
            Ok(o) => {
                let mut text = String::from_utf8_lossy(&o.stdout).into_owned();
                text.push_str(&String::from_utf8_lossy(&o.stderr));
                print!("{}", text);
                fact.set("output", text);
                fact.set("exit_code", o.status.code().map(|c| c as f64).unwrap_or(-1.0));
            }
            Err(e) => fact.set("error", format!("could not run the smoke script: {}", e)),
        }
        if ctl.send(fact).is_err() || ctl.verdict().is_err() {
            return 1;
        }
    }

    if wanted.iter().any(|w| w == "egress") {
        let fact = Json::obj().with("type", "fact").with("check", "egress").with("attempt", 1u32);
        if ctl.send(egress_facts(fact)).is_err() || ctl.verdict().is_err() {
            return 1;
        }
    }

    if wanted.iter().any(|w| w == "graphics") {
        println!("asta-agent: check graphics");
        let (fact, hello) = graphics_facts(Json::obj().with("type", "fact").with("check", "graphics").with("attempt", 1u32));
        // The host takes its screenshot before answering; then the window can go.
        let sent = ctl.send(fact).is_ok() && ctl.verdict().is_ok();
        if let Some(mut h) = hello {
            let _ = h.kill();
            let _ = h.wait();
        }
        if !sent {
            return 1;
        }
    }

    // GUI apps: each starts, the host types into it (QEMU sendkey) while it
    // grades the first fact, then the second fact shows what the app made of it.
    let mut apps: Vec<std::process::Child> = Vec::new();
    for (check, program, args, ready, done) in [
        ("term", "/asta/asta-term", &["--", "/usr/bin/bash", "--norc", "--noprofile", "-i"][..], "bash-", "typed-ok"),
        ("calc", "/asta/asta-calc", &[][..], "display=0", "display=42"),
        // Claude Code ends in some test sandboxes (no TLS); keep the window for the screenshot.
        ("term-claude", "/asta/asta-term", &["--", "/usr/bin/bash", "-c", "for i in $(seq 900); do [ -x /persist/agents/bin/claude ] && break; sleep 1; done; /persist/agents/bin/claude; exec sleep 600"][..], "Claude Code", ""),
        // Doom: downloads Freedoom through the egress proxy first, so it takes a while.
        ("doom", "/current/bin/asta-doom", &[][..], "frames=", "frames="),
    ] {
        if !wanted.iter().any(|w| w == check) {
            continue;
        }
        println!("asta-agent: check {}", check);
        let state = format!("/tmp/{}.state", check);
        let _ = fs::remove_file(&state);
        let mut cmd = std::process::Command::new(program);
        cmd.args(args).env("WAYLAND_DISPLAY", "wayland-0").env("ASTA_APP_STATE", &state).env("HOME", "/root").env("PATH", "/usr/bin:/asta");
        if let Ok(proxy) = fs::read_to_string("/sys/firmware/qemu_fw_cfg/by_name/opt/asta/egress/raw") {
            cmd.env("HTTPS_PROXY", format!("http://{}", proxy.trim()));
        }
        // A test sandbox that intercepts TLS hands its root certificate to the test.
        if let Ok(ca) = fs::read("/sys/firmware/qemu_fw_cfg/by_name/opt/asta/test-ca/raw") {
            if fs::write("/tmp/test-ca.pem", ca).is_ok() {
                cmd.env("CURL_CA_BUNDLE", "/tmp/test-ca.pem");
            }
        }
        let mut fact = Json::obj().with("type", "fact").with("check", check).with("attempt", 1u32);
        match cmd.spawn() {
            Ok(c) => apps.push(c),
            Err(e) => fact.set("error", format!("{}: {}", program, e)),
        }
        fact.set("text", wait_for_text(&state, ready, if check == "doom" { 900 } else { 180 }));
        if ctl.send(fact).is_err() || ctl.verdict().is_err() {
            return 1;
        }
        if !done.is_empty() {
            let after = format!("{}-result", check);
            let fact = Json::obj().with("type", "fact").with("check", after.as_str()).with("attempt", 1u32).with("text", wait_for_text(&state, done, 60));
            if ctl.send(fact).is_err() || ctl.verdict().is_err() {
                return 1;
            }
        }
    }
    for mut a in apps {
        let _ = a.kill();
        let _ = a.wait();
    }

    if wanted.iter().any(|w| w == "install") {
        println!("asta-agent: check install (live ISO onto /dev/vda)");
        let mut out = Json::obj();
        out.set("live", fs::read_to_string("/run/asta-live").unwrap_or_default());
        out.set("mounts", fs::read_to_string("/proc/mounts").unwrap_or_default());
        out.set("plan", run_out("/asta/asta", &["install", "/dev/vda"]));
        out.set("refuse_partition", run_out("/asta/asta", &["install", "/dev/vda1", "--yes"]));
        out.set("install", run_out_for("/asta/asta", &["install", "/dev/vda", "--yes"], 2400));
        let fact = Json::obj().with("type", "fact").with("check", "install").with("attempt", 1u32).with("steps", out);
        if ctl.send(fact).is_err() || ctl.verdict().is_err() {
            return 1;
        }
    }
    if wanted.iter().any(|w| w == "installed") {
        let mut out = Json::obj();
        out.set("mounts", fs::read_to_string("/proc/mounts").unwrap_or_default());
        out.set("gen", run_out("/asta/gen", &["status"]));
        out.set("probe", run_out("/current/bin/asta-probe", &[]));
        let fact = Json::obj().with("type", "fact").with("check", "installed").with("attempt", 1u32).with("steps", out);
        if ctl.send(fact).is_err() || ctl.verdict().is_err() {
            return 1;
        }
    }

    if wanted.iter().any(|w| w == "bootprep") {
        println!("asta-agent: check bootprep (a second generation for AstaBoot)");
        let mut steps = Json::obj();
        // A copy of generation 1 as generation 2 (no compiling), confirmed.
        steps.set("rollback", run_out_for("/asta/gen", &["rollback", "1"], 300));
        // No Claude login in tests: the watcher confirms it once its checks pass.
        let start = std::time::Instant::now();
        while fs::read_to_string("/persist/generations/2/status").map(|s| s.trim() != "confirmed").unwrap_or(true) && start.elapsed() < Duration::from_secs(300) {
            std::thread::sleep(Duration::from_secs(1));
        }
        steps.set("status", fs::read_to_string("/persist/generations/2/status").unwrap_or_default());
        steps.set("boot_list", fs::read_to_string("/boot/EFI/asta/generations.txt").unwrap_or_else(|e| format!("error: {}", e)));
        let fact = Json::obj().with("type", "fact").with("check", "bootprep").with("attempt", 1u32).with("steps", steps);
        if ctl.send(fact).is_err() || ctl.verdict().is_err() {
            return 1;
        }
    }

    if wanted.iter().any(|w| w == "booted") {
        println!("asta-agent: check booted (the generation AstaBoot was asked for)");
        let steps = Json::obj()
            .with("cmdline", fs::read_to_string("/proc/cmdline").unwrap_or_default())
            .with("current", fs::read_link("/persist/current").map(|p| p.display().to_string()).unwrap_or_default())
            .with("boot_list", fs::read_to_string("/boot/EFI/asta/generations.txt").unwrap_or_else(|e| format!("error: {}", e)));
        let fact = Json::obj().with("type", "fact").with("check", "booted").with("attempt", 1u32).with("steps", steps);
        if ctl.send(fact).is_err() || ctl.verdict().is_err() {
            return 1;
        }
    }

    if wanted.iter().any(|w| w == "pkg") {
        println!("asta-agent: check pkg (a prompt package, with a stand-in for Claude)");
        let fact = Json::obj().with("type", "fact").with("check", "pkg").with("attempt", 1u32).with("steps", pkg_steps());
        if ctl.send(fact).is_err() || ctl.verdict().is_err() {
            return 1;
        }
    }

    if wanted.iter().any(|w| w == "world") {
        println!("asta-agent: check world (Alpine, through the egress proxy)");
        let fact = Json::obj().with("type", "fact").with("check", "world").with("attempt", 1u32).with("steps", world_steps());
        if ctl.send(fact).is_err() || ctl.verdict().is_err() {
            return 1;
        }
    }

    if wanted.iter().any(|w| w == "rescue") {
        println!("asta-agent: check rescue (a broken generation slipped through; the rescue agent repairs it)");
        let fact = Json::obj().with("type", "fact").with("check", "rescue").with("attempt", 1u32).with("steps", rescue_steps(&cfg));
        if ctl.send(fact).is_err() || ctl.verdict().is_err() {
            return 1;
        }
    }

    if wanted.iter().any(|w| w == "selfedit") {
        println!("asta-agent: check selfedit (builds in the VM; slow without KVM)");
        let fact = Json::obj().with("type", "fact").with("check", "selfedit").with("attempt", 1u32).with("steps", selfedit_steps());
        if ctl.send(fact).is_err() || ctl.verdict().is_err() {
            return 1;
        }
    }

    for check in ["network", "wifi"] {
        if wanted.iter().any(|w| w == check) {
            println!("asta-agent: check {}", check);
            let fact = Json::obj().with("type", "fact").with("check", check).with("attempt", 1u32);
            let fact = if check == "network" { network_facts(fact, &cfg) } else { wifi_facts(fact) };
            if ctl.send(fact).is_err() || ctl.verdict().is_err() {
                return 1;
            }
        }
    }

    if let Some(watch) = console_watch {
        println!("asta-agent: check console (waiting for Claude Code on the main console)");
        let fact = match watch.join() {
            Ok(f) => f,
            Err(_) => Json::obj().with("type", "fact").with("check", "console").with("attempt", 1u32).with("error", "the console watcher failed"),
        };
        if ctl.send(fact).is_err() || ctl.verdict().is_err() {
            return 1;
        }
    }

    for (name, prompt) in CHECKS {
        if !wanted.iter().any(|w| w == name) {
            continue;
        }
        for attempt in 1..=2u32 {
            println!("asta-agent: check {} attempt {}", name, attempt);
            if *name == "write" {
                let _ = fs::remove_file("/tmp/ergo.txt");
            }
            let mut agent = match Agent::new(cfg.clone(), SYSTEM, TOOLS) {
                Ok(a) => a,
                Err(e) => {
                    eprintln!("asta-agent: {}", e);
                    return 1;
                }
            };
            let result = agent.ask(
                prompt,
                |d| {
                    if let Delta::Text(t) = d {
                        print!("{}", t);
                        std::io::stdout().flush().ok();
                    }
                },
                |name, input| {
                    println!("\n[{}] {}", name, input.str("path").unwrap_or(""));
                    run_tool(name, input)
                },
            );
            println!();
            let mut fact = Json::obj().with("type", "fact").with("check", *name).with("attempt", attempt);
            match result {
                Ok(reply) => fact.set("reply", reply),
                Err(e) => fact.set("error", e),
            }
            match *name {
                "write" => match fs::read("/tmp/ergo.txt") {
                    Ok(bytes) => fact.set("file", String::from_utf8_lossy(&bytes).into_owned()),
                    Err(_) => fact.set("file", Json::Null),
                },
                // A failed listing is reported as an error, never as 0 entries:
                // a reply of "0" must not be able to pass the check.
                "count" => match list_dir("/") {
                    Ok(names) => fact.set("entries", names.len()),
                    Err(e) => fact.set("entries_error", e.to_string()),
                },
                _ => {}
            }
            if let Err(e) = ctl.send(fact) {
                eprintln!("asta-agent: ctl: {}", e);
                return 1;
            }
            match ctl.verdict() {
                Ok(v) if v == "retry" => continue,
                Ok(_) => break,
                Err(e) => {
                    eprintln!("asta-agent: ctl: {}", e);
                    return 1;
                }
            }
        }
    }
    let _ = ctl.send(Json::obj().with("type", "done"));
    0
}
