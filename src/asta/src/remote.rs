//! `asta remote`: this machine's system history (/src: every change, every
//! generation tag) kept in a git repository of the person's own, such as a
//! private GitHub repository.
//!
//!   asta remote set URL      use URL (https) and push now
//!   asta remote push         push now (gen does this after every confirmed generation)
//!   asta remote restore URL  on a fresh install: take that history, then add this
//!                            install's release on top (like asta upgrade does)
//!   asta remote off          stop pushing (the remote repository is left alone)
//!   asta remote              where it pushes, and how the last push went
//!
//! Pushed: main, the gen-N tags, and the vendor branch (refs/asta/upstream,
//! as the branch asta-upstream). Only /src: settings, keys, logins and home
//! folders live elsewhere and are never pushed (but anything written into
//! /src is: keep the repository private).
//!
//! The token is the one `asta upgrade --token` saves (root-only). git gets it
//! through its environment (only root can read a root process's), never on a
//! command line or in git's config.

use std::fs;
use std::process::{Command, Stdio};

const SRC: &str = "/persist/src";
const LAST: &str = "/persist/asta/remote-last-push";
const TOKEN: &str = "/persist/asta/github.token";

type R<T> = Result<T, String>;

pub fn main(args: &[&str]) -> R<u8> {
    match args {
        [] => show(),
        ["set", url] => set(url),
        ["push"] => push(false),
        ["push", "--quiet"] => push(true),
        ["restore", url] => restore(url),
        ["off"] => off(),
        _ => Err("usage: asta remote [set URL | push | restore URL | off]".into()),
    }
}

fn need_root() -> R<()> {
    use std::os::unix::fs::MetadataExt;
    if fs::metadata("/proc/self").map(|m| m.uid()).unwrap_or(1) != 0 {
        return Err("asta remote needs root".into());
    }
    Ok(())
}

fn valid_url(u: &str) -> bool {
    u.starts_with("https://") && u.len() <= 300 && u.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_./:~@".contains(&b)) && !u.contains("..")
}

fn token() -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let m = fs::symlink_metadata(TOKEN).ok()?;
    if !m.is_file() || m.uid() != 0 || m.mode() & 0o077 != 0 {
        return None;
    }
    let t = fs::read_to_string(TOKEN).ok()?.trim().to_string();
    (!t.is_empty() && t.len() <= 255 && t.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')).then_some(t)
}

fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b = [chunk.first().copied().unwrap_or(0), chunk.get(1).copied().unwrap_or(0), chunk.get(2).copied().unwrap_or(0)];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for (i, shift) in [18u32, 12, 6, 0].into_iter().enumerate() {
            if i <= chunk.len() {
                let idx = usize::try_from((n >> shift) & 63).unwrap_or(0);
                out.push(char::from(T.get(idx).copied().unwrap_or(b'A')));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// git in /src, with the token (if any) for HTTPS, the proxy and test CA
/// like other downloads, and never a prompt.
fn git(args: &[&str]) -> R<String> {
    let mut cmd = Command::new("/usr/bin/git");
    cmd.args(["-C", SRC, "-c", "user.name=asta", "-c", "user.email=asta@localhost"]).args(args).stdin(Stdio::null()).env("GIT_TERMINAL_PROMPT", "0");
    if let Some(t) = token() {
        let auth = base64(format!("x-access-token:{}", t).as_bytes());
        cmd.env("GIT_CONFIG_COUNT", "1").env("GIT_CONFIG_KEY_0", "http.extraHeader").env("GIT_CONFIG_VALUE_0", format!("Authorization: Basic {}", auth));
    }
    crate::agents::download_env(&mut cmd)?;
    if let Ok(ca) = std::env::var("CURL_CA_BUNDLE") {
        cmd.env("GIT_SSL_CAINFO", ca);
    }
    if fs::metadata("/run/asta/download-ca.pem").is_ok() {
        cmd.env("GIT_SSL_CAINFO", "/run/asta/download-ca.pem");
    }
    let out = cmd.output().map_err(|e| format!("git: {}", e))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        Err(format!("git {}: {}", args.first().unwrap_or(&""), String::from_utf8_lossy(&out.stderr).trim().lines().last().unwrap_or("failed")))
    }
}

fn origin() -> Option<String> {
    git(&["remote", "get-url", "origin"]).ok().filter(|u| !u.is_empty())
}

fn show() -> R<u8> {
    match origin() {
        Some(u) => println!("pushing /src to {}", u),
        None => println!("no remote (asta remote set URL)"),
    }
    if let Ok(last) = fs::read_to_string(LAST) {
        print!("last push: {}", last);
    }
    Ok(0)
}

fn set(url: &str) -> R<u8> {
    need_root()?;
    if !valid_url(url) {
        return Err("give an https URL, like https://github.com/you/my-asta.git".into());
    }
    if origin().is_some() {
        git(&["remote", "set-url", "origin", url])?;
    } else {
        git(&["remote", "add", "origin", url])?;
    }
    if token().is_none() && url.starts_with("https://github.com/") {
        println!("(No GitHub token saved: a private repository needs one with Contents read and write.");
        println!(" Save it with: asta upgrade --token)");
    }
    push(false)
}

fn off() -> R<u8> {
    need_root()?;
    if origin().is_some() {
        git(&["remote", "remove", "origin"])?;
    }
    println!("not pushing any more (the remote repository is left as it is)");
    Ok(0)
}

fn push(quiet: bool) -> R<u8> {
    need_root()?;
    let Some(url) = origin() else {
        return if quiet { Ok(0) } else { Err("no remote (asta remote set URL)".into()) };
    };
    let mut refs = vec!["refs/heads/main:refs/heads/main".to_string(), "refs/tags/gen-*:refs/tags/gen-*".to_string()];
    if git(&["rev-parse", "--verify", "-q", "refs/asta/upstream"]).is_ok() {
        refs.push("+refs/asta/upstream:refs/heads/asta-upstream".into());
    }
    let mut args = vec!["push", "--porcelain", "origin"];
    args.extend(refs.iter().map(String::as_str));
    let when = String::from_utf8_lossy(&Command::new("/usr/bin/date").arg("-Is").output().map(|o| o.stdout).unwrap_or_default()).trim().to_string();
    let result = git(&args);
    let line = match &result {
        Ok(_) => format!("{} ok ({})\n", when, url),
        Err(e) => format!("{} FAILED: {}\n", when, e),
    };
    let _ = fs::write(LAST, &line);
    match result {
        Ok(_) => {
            if !quiet {
                println!("pushed /src to {}", url);
            }
            Ok(0)
        }
        Err(e) => Err(format!("push to {} failed: {} (a rejected push means the remote has history this machine doesn't: asta remote restore on a fresh install, or fix it by hand in /src)", url, e)),
    }
}

/// A fresh install takes over a remote's history: its main becomes /src's
/// main, its asta-upstream the vendor branch; then this install's own
/// release (newer, or the same) is merged on top, as asta upgrade would.
fn restore(url: &str) -> R<u8> {
    need_root()?;
    if !valid_url(url) {
        return Err("give an https URL, like https://github.com/you/my-asta.git".into());
    }
    let commits: u32 = git(&["rev-list", "--count", "HEAD"])?.parse().unwrap_or(0);
    if commits != 1 {
        return Err("/src already has history of its own: restore is for a fresh install".into());
    }
    let factory = git(&["rev-parse", "HEAD"])?;
    let factory_tree = git(&["rev-parse", "HEAD^{tree}"])?;
    if origin().is_some() {
        git(&["remote", "set-url", "origin", url])?;
    } else {
        git(&["remote", "add", "origin", url])?;
    }
    git(&["fetch", "--tags", "origin", "+refs/heads/main:refs/remotes/origin/main", "+refs/heads/asta-upstream:refs/remotes/origin/asta-upstream"])
        .or_else(|_| git(&["fetch", "--tags", "origin", "+refs/heads/main:refs/remotes/origin/main"]))?;
    git(&["reset", "-q", "--hard", "refs/remotes/origin/main"])?;
    let their_upstream = git(&["rev-parse", "--verify", "-q", "refs/remotes/origin/asta-upstream"]).ok().filter(|r| !r.is_empty());
    let Some(base) = their_upstream else {
        println!("restored /src from {} (it has no asta-upstream branch, so this install's release wasn't merged in)", url);
        return finish();
    };
    git(&["update-ref", "refs/asta/upstream", &base])?;
    // This install's release, on top of theirs: the same merge an upgrade makes.
    if git(&["rev-parse", &format!("{}^{{tree}}", base)])? == factory_tree {
        println!("restored /src from {} (same Asta release)", url);
        return finish();
    }
    let release = git(&["commit-tree", &factory_tree, "-p", &base, "-m", &format!("Asta release of this install (factory commit {})", factory.get(..12).unwrap_or(&factory))])?;
    git(&["update-ref", "refs/asta/upstream", &release])?;
    match git(&["merge", "--no-edit", "-m", "Restore onto this install's Asta release", &release]) {
        Ok(_) => {
            println!("restored /src from {}, with this install's newer Asta release merged in", url);
            finish()
        }
        Err(_) => {
            let conflicts = git(&["diff", "--name-only", "--diff-filter=U"]).unwrap_or_default();
            println!("Restored, but this install's release conflicts with the restored changes in:");
            for f in conflicts.lines() {
                println!("  /src/{}", f);
            }
            println!("Resolve them (git add each), git -C /src commit, then: gen build -m restore && gen switch");
            Ok(1)
        }
    }
}

fn finish() -> R<u8> {
    println!("Building it: gen build -m restore && gen switch");
    let ok = Command::new("/asta/gen").args(["build", "-m", "restored from the remote"]).status().map(|s| s.success()).unwrap_or(false)
        && Command::new("/asta/gen").arg("switch").status().map(|s| s.success()).unwrap_or(false);
    if ok {
        Ok(0)
    } else {
        Err("gen build or switch failed: the restored source is in /src; fix it and gen build again".into())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn base64_matches_the_standard() {
        assert_eq!(super::base64(b""), "");
        assert_eq!(super::base64(b"f"), "Zg==");
        assert_eq!(super::base64(b"fo"), "Zm8=");
        assert_eq!(super::base64(b"foo"), "Zm9v");
        assert_eq!(super::base64(b"x-access-token:abc"), "eC1hY2Nlc3MtdG9rZW46YWJj");
    }
}
