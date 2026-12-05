//! Coding agents: the registry (/etc/asta/agents.conf, in the boot image)
//! and installing one into /persist/agents, checked against its pinned
//! SHA-256 before anything is unpacked. Nothing here is in Asta's images:
//! every agent is downloaded by the person's choice.

use std::fs::{self, File};
use std::io::Write;
use std::os::fd::AsFd;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};

pub const REGISTRY: &str = "/etc/asta/agents.conf";
pub const DIR: &str = "/persist/agents";
/// On PATH for everyone: the installed agents' commands.
pub const BIN: &str = "/persist/agents/bin";

#[derive(Clone, Debug, Default)]
pub struct Agent {
    pub name: String,
    pub title: String,
    pub version: String,
    pub url: String,
    pub sha256: String,
    pub member: Option<String>,
    pub binary: String,
    pub login: String,
}

fn plain(s: &str, extra: &[u8]) -> bool {
    !s.is_empty() && s.len() <= 200 && s.bytes().all(|b| b.is_ascii_alphanumeric() || extra.contains(&b))
}

impl Agent {
    fn valid(&self) -> Result<(), String> {
        let ok = plain(&self.name, b"-")
            && plain(&self.version, b".-+")
            && self.url.starts_with("https://")
            && plain(&self.url, b":/._-+%~")
            && self.sha256.len() == 64
            && self.sha256.bytes().all(|b| b.is_ascii_hexdigit())
            && plain(&self.binary, b"-_.")
            && !self.binary.starts_with('.')
            && self.member.as_deref().is_none_or(|m| plain(m, b"/._-+") && !m.starts_with('/') && !m.split('/').any(|p| p == ".." || p.is_empty()));
        if ok {
            Ok(())
        } else {
            Err(format!("agent {:?} in {} has a bad field", self.name, REGISTRY))
        }
    }

    /// Where this version lives once installed.
    pub fn path(&self) -> String {
        format!("{}/{}-{}/{}", DIR, self.name, self.version, self.binary)
    }

    pub fn installed(&self) -> bool {
        fs::symlink_metadata(self.path()).map(|m| m.is_file()).unwrap_or(false)
            && fs::read_link(format!("{}/{}", BIN, self.binary)).map(|t| t.to_string_lossy() == self.path()).unwrap_or(false)
    }
}

/// Every agent in the registry, in its order.
pub fn registry() -> Result<Vec<Agent>, String> {
    let text = fs::read_to_string(REGISTRY).map_err(|e| format!("{}: {}", REGISTRY, e))?;
    let mut out: Vec<Agent> = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            out.push(Agent { name: name.to_string(), ..Agent::default() });
            continue;
        }
        let (Some(a), Some((k, v))) = (out.last_mut(), line.split_once('=')) else { continue };
        let v = v.trim().to_string();
        match k.trim() {
            "title" => a.title = v,
            "version" => a.version = v,
            "url" => a.url = v,
            "sha256" => a.sha256 = v.to_ascii_lowercase(),
            "member" => a.member = (v != "-").then_some(v),
            "binary" => a.binary = v,
            "login" => a.login = v,
            _ => {}
        }
    }
    for a in &out {
        a.valid()?;
    }
    Ok(out)
}

pub fn find(name: &str) -> Result<Agent, String> {
    registry()?.into_iter().find(|a| a.name == name).ok_or_else(|| format!("no coding agent called {:?} (asta agent list)", name))
}

/// The proxy and CA bundle downloads need: Asta's egress proxy when the host
/// provides one; and, only in a test VM, the test's own CA (from fw_cfg).
pub fn download_env(cmd: &mut Command) -> Result<(), String> {
    if let Ok(proxy) = std::env::var("ASTA_EGRESS") {
        cmd.env("HTTPS_PROXY", format!("http://{}", proxy));
    } else if let Ok(env) = fs::read_to_string("/run/asta/env") {
        if let Some(p) = env.lines().find_map(|l| l.strip_prefix("export HTTPS_PROXY=")) {
            cmd.env("HTTPS_PROXY", p.trim_matches('"'));
        }
    }
    if let Ok(test_ca) = fs::read("/sys/firmware/qemu_fw_cfg/by_name/opt/asta/test-ca/raw") {
        let mut bundle = fs::read("/etc/ssl/certs/ca-certificates.crt").unwrap_or_default();
        bundle.extend_from_slice(&test_ca);
        fs::create_dir_all("/run/asta").map_err(|e| e.to_string())?;
        fs::write("/run/asta/download-ca.pem", bundle).map_err(|e| e.to_string())?;
        cmd.env("CURL_CA_BUNDLE", "/run/asta/download-ca.pem");
    }
    Ok(())
}

pub fn run(cmd: &mut Command, what: &str) -> Result<String, String> {
    let out = cmd.output().map_err(|e| format!("{}: {}", what, e))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(format!("{} failed: {}", what, String::from_utf8_lossy(&out.stderr).trim()))
    }
}

/// Download, check and install `a` (as root), then point its command at it.
/// Progress goes to `tty`.
pub fn install(a: &Agent, tty: &mut File) -> Result<(), String> {
    a.valid()?;
    fs::create_dir_all(BIN).map_err(|e| format!("{}: {}", BIN, e))?;
    for d in [DIR, BIN] {
        fs::set_permissions(d, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
    }
    let work = format!("{}/.download-{}", DIR, a.name);
    if fs::symlink_metadata(&work).is_ok() {
        fs::remove_dir_all(&work).map_err(|e| format!("{}: {}", work, e))?;
    }
    fs::create_dir(&work).map_err(|e| format!("{}: {}", work, e))?;
    fs::set_permissions(&work, fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
    let result = (|| -> Result<(), String> {
        let file = format!("{}/download", work);
        let _ = tty.write_all(asta_sys::terminal_text(tty.as_fd(), &format!("Downloading {} {}\n", a.title, a.version)).as_bytes());
        // curl quietly (its progress bar floods a serial line), and our own
        // one-line progress every 2 s instead.
        let err = tty.try_clone().map_err(|e| e.to_string())?;
        let mut curl = Command::new("/usr/bin/curl");
        curl.args(["-fsSL", "--proto", "=https", "--proto-redir", "=https", "--retry", "2", "--max-filesize", "600000000", "-o", &file, &a.url])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(err);
        download_env(&mut curl)?;
        let mut child = curl.spawn().map_err(|e| format!("curl: {}", e))?;
        let started = std::time::Instant::now();
        let st = loop {
            if let Some(st) = child.try_wait().map_err(|e| format!("curl: {}", e))? {
                break st;
            }
            std::thread::sleep(std::time::Duration::from_secs(2));
            let mb = fs::metadata(&file).map(|m| m.len() >> 20).unwrap_or(0);
            let _ = tty.write_all(format!("\r  {} MB, {} s ", mb, started.elapsed().as_secs()).as_bytes());
        };
        let _ = tty.write_all(b"\r");
        if !st.success() {
            return Err(format!("the download failed ({})", st));
        }
        let sum = run(Command::new("/usr/bin/sha256sum").arg(&file), "sha256sum")?;
        if sum.split_whitespace().next() != Some(a.sha256.as_str()) {
            return Err(format!("{} doesn't match its pinned SHA-256; not installing it", a.url));
        }
        let program = match &a.member {
            None => file.clone(),
            Some(m) => {
                let x = format!("{}/x", work);
                fs::create_dir(&x).map_err(|e| e.to_string())?;
                run(Command::new("/usr/bin/tar").args(["-xzf", &file, "-C", &x, "--no-same-owner", "--no-same-permissions", "--", m]), "tar")?;
                let p = format!("{}/{}", x, m);
                if !fs::symlink_metadata(&p).map(|md| md.is_file()).unwrap_or(false) {
                    return Err(format!("{} isn't a program in the download", m));
                }
                p
            }
        };
        let dest_dir = format!("{}/{}-{}", DIR, a.name, a.version);
        if fs::symlink_metadata(&dest_dir).is_ok() {
            fs::remove_dir_all(&dest_dir).map_err(|e| e.to_string())?;
        }
        fs::create_dir(&dest_dir).map_err(|e| e.to_string())?;
        fs::set_permissions(&dest_dir, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
        fs::rename(&program, a.path()).map_err(|e| format!("{}: {}", a.path(), e))?;
        fs::set_permissions(a.path(), fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
        let link = format!("{}/{}", BIN, a.binary);
        let tmp = format!("{}.new", link);
        let _ = fs::remove_file(&tmp);
        std::os::unix::fs::symlink(a.path(), &tmp).map_err(|e| e.to_string())?;
        fs::rename(&tmp, &link).map_err(|e| e.to_string())?;
        Ok(())
    })();
    let _ = fs::remove_dir_all(&work);
    result?;
    let _ = tty.write_all(asta_sys::terminal_text(tty.as_fd(), &format!("Installed {} as {}. To sign in: {}.\n", a.title, a.binary, a.login)).as_bytes());
    Ok(())
}
