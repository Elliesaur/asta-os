//! Talking to a model without the host's keyproxy: straight to OpenRouter
//! with the person's own key, over HTTPS by the seed's curl (its TLS, never
//! ours). Used when Asta runs on its own (virt-manager, real hardware).
//!
//! The key lives in /persist/asta/openrouter.key, root's only (0600). It never
//! appears on a command line: curl reads it from a private config file.

use crate::consoles::Consoles;
use agent_core::json::Json;
use agent_core::stream::{request_body, Config, Delta, Reply, ReplyStream};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::process::{Command, Stdio};

pub const KEY_FILE: &str = "/persist/asta/openrouter.key";
const ENDPOINT: &str = "https://openrouter.ai/api/v1/messages";
const PRIVATE_DIR: &str = "/run/asta/agent";
const MAX_REPLY: usize = 8 * 1024 * 1024;

fn valid_key(k: &str) -> bool {
    k.starts_with("sk-or-") && (20..=200).contains(&k.len()) && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The stored key, if there is a good one: a regular file of root's, private.
pub fn load_key() -> Option<String> {
    const O_NOFOLLOW: i32 = 0o400_000;
    let f = fs::OpenOptions::new().read(true).custom_flags(O_NOFOLLOW).open(KEY_FILE).ok()?;
    let m = f.metadata().ok()?;
    if !m.is_file() || m.uid() != 0 || m.mode() & 0o077 != 0 {
        return None;
    }
    let mut s = String::new();
    f.take(512).read_to_string(&mut s).ok()?;
    let k = s.trim().to_string();
    valid_key(&k).then_some(k)
}

/// Ask for a key on the console(s) (not echoed), and keep it root-only.
pub fn ask_key(con: &mut Consoles) -> Result<String, String> {
    con.say("Asta talks to models through OpenRouter with your own key (https://openrouter.ai/keys).\n");
    con.say(&format!("It's kept on this machine, readable by root only ({}).\n", KEY_FILE));
    con.say("OpenRouter key (sk-or-..., not shown; Enter to skip): ");
    con.echo(false);
    let line = con.read_line(600);
    con.echo(true);
    con.say("\n");
    let key = line.unwrap_or_default().trim().to_string();
    if key.is_empty() {
        return Err("no key given".into());
    }
    if !valid_key(&key) {
        return Err("that doesn't look like an OpenRouter key (sk-or-...)".into());
    }
    let dir = std::path::Path::new(KEY_FILE).parent().ok_or("bad key path")?;
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let tmp = format!("{}.new", KEY_FILE);
    let _ = fs::remove_file(&tmp);
    fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp).and_then(|mut f| f.write_all(format!("{}\n", key).as_bytes())).map_err(|e| format!("{}: {}", tmp, e))?;
    fs::rename(&tmp, KEY_FILE).map_err(|e| e.to_string())?;
    con.say("Key saved.\n");
    Ok(key)
}

/// A new file in a directory only this user can enter.
fn private_file(tag: &str) -> Result<(String, fs::File), String> {
    use std::os::unix::fs::DirBuilderExt;
    let _ = fs::create_dir_all("/run/asta");
    match fs::DirBuilder::new().mode(0o700).create(PRIVATE_DIR) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(format!("{}: {}", PRIVATE_DIR, e)),
    }
    let m = fs::symlink_metadata(PRIVATE_DIR).map_err(|e| e.to_string())?;
    if !m.is_dir() || Some(m.uid()) != fs::metadata("/proc/self").ok().map(|s| s.uid()) || m.permissions().mode() & 0o077 != 0 {
        return Err(format!("{} isn't private to this user", PRIVATE_DIR));
    }
    let path = format!("{}/{}-{}", PRIVATE_DIR, tag, std::process::id());
    let _ = fs::remove_file(&path);
    let f = fs::OpenOptions::new().read(true).write(true).create_new(true).mode(0o600).open(&path).map_err(|e| format!("{}: {}", path, e))?;
    Ok((path, f))
}

/// One streamed Messages API call to OpenRouter.
pub fn send(cfg: &Config, key: &str, system: &str, tools: &[Json], messages: &[Json], on_delta: &mut dyn FnMut(Delta)) -> Result<Reply, String> {
    if !valid_key(key) {
        return Err("bad OpenRouter key".into());
    }
    let body = request_body(cfg, system, tools, messages);
    let (conf_path, mut conf) = private_file("curl")?;
    conf.write_all(format!("header = \"Authorization: Bearer {}\"\n", key).as_bytes()).map_err(|e| e.to_string())?;
    drop(conf);
    let (head_path, _head) = private_file("headers")?;
    let mut child = Command::new("/usr/bin/curl")
        .args(["-sS", "-N", "--max-time", "300", "--proto", "=https", "-K", &conf_path, "-D", &head_path])
        .args(["-H", "Content-Type: application/json", "-H", "anthropic-version: 2023-06-01", "-H", "User-Agent: asta-agent"])
        .args(["--data-binary", "@-", ENDPOINT])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("curl: {}", e))?;
    let written = child.stdin.take().map(|mut i| i.write_all(body.as_bytes()));
    let mut stream = ReplyStream::new();
    let mut total = 0usize;
    if let Some(mut out) = child.stdout.take() {
        let mut buf = [0u8; 16384];
        loop {
            match out.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    total = total.saturating_add(n);
                    if total > MAX_REPLY {
                        let _ = child.kill();
                        break;
                    }
                    stream.feed(buf.get(..n).unwrap_or(&[]), on_delta);
                }
            }
        }
    }
    let mut err = String::new();
    if let Some(mut e) = child.stderr.take() {
        let _ = e.by_ref().take(4096).read_to_string(&mut err);
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    let _ = fs::remove_file(&conf_path);
    let headers = fs::read_to_string(&head_path).unwrap_or_default();
    let _ = fs::remove_file(&head_path);
    if let Some(Err(e)) = written {
        return Err(format!("sending the request: {}", e));
    }
    // The last status line (a proxy's "200 Connection established" comes first).
    let code: u16 = headers.lines().rfind(|l| l.starts_with("HTTP/")).and_then(|l| l.split_whitespace().nth(1)).and_then(|c| c.parse().ok()).unwrap_or(0);
    if code == 0 {
        return Err(format!("can't reach OpenRouter ({}): {}", status, err.trim()));
    }
    stream.finish(code)
}
