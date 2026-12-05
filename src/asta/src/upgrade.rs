//! `asta upgrade`: install a newer Asta on this machine, keeping everything
//! made here (files, settings, agents, and the system changes this install
//! and its agent made to /src).
//!
//!   asta upgrade [--yes]            the newest release, from GitHub (asta-update-vN)
//!   asta upgrade --from DIR [--yes] a bundle in a folder (host/update-bundle.sh make)
//!   asta upgrade --continue [--yes] after resolving merge conflicts in /src
//!   asta upgrade --status           this version, and any upgrade in progress
//!   asta upgrade --token            save a GitHub token (for a private repository)
//!   asta upgrade --reboot           restart now, to start a staged upgrade
//!
//! In order, and nothing on the boot partition changes until the last steps:
//! 1. fetch the bundle into a root-only folder, size-capped;
//! 2. check its manifest's signature (ssh-keygen -Y verify, post-quantum key
//!    in /etc/asta/update-signers), then the manifest's strict format; refuse
//!    anything not newer than this version;
//! 3. check every file against the manifest's size and SHA-256; if it was
//!    built for another seed (/usr), fetch, check and unpack that seed
//!    (seed.rs) into /persist/seeds;
//! 4. add the new source on top of the vendor branch (refs/asta/upstream: the
//!    Asta source as released, the parent of every release commit) and merge
//!    it into /src's main. Local commits survive; conflicts stop here, for
//!    the coding agent (or the person) to resolve, then `--continue`;
//! 5. `gen build` the merged source (a generation, not switched to yet),
//!    with the new seed on /usr if there is one;
//! 6. put the new boot image next to the old one (EFI/asta/linux.next.efi),
//!    then EFI/asta/upgrade.txt, the state AstaBoot reads, last.
//!
//! Then a restart. AstaBoot tries the new image (twice at most) with
//! `asta.upgrade=N`; init switches to generation N on probation. Kept
//! (`gen keep`): `--commit` makes the new image the boot image. Rolled back
//! (failed checks, a rejection, a restart during probation): `--abort` puts
//! the old image, /src and the vendor branch back and restarts. If the new
//! image never starts, AstaBoot boots the old one with `asta.upgrade-failed`
//! and init runs `--boot-failed`. Either way, the next console session says
//! what happened.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::process::{Command, Stdio};

pub(crate) const STATE: &str = "/persist/asta/upgrade";
const INCOMING: &str = "/persist/asta/upgrade/incoming";
const PENDING: &str = "/persist/asta/upgrade/pending";
const RESULT: &str = "/persist/asta/upgrade/result";
const ESP: &str = "/boot/EFI/asta";
const KERNEL: &str = "/boot/EFI/asta/linux.efi";
const NEXT: &str = "/boot/EFI/asta/linux.next.efi";
const PREVIOUS: &str = "/boot/EFI/asta/linux.prev.efi";
const UPGRADE_TXT: &str = "/boot/EFI/asta/upgrade.txt";
const VERSION: &str = "/etc/asta/version";
const SIGNERS: &str = "/etc/asta/update-signers";
const CONF: &str = "/etc/asta/update.conf";
const TOKEN: &str = "/persist/asta/github.token";
const SRC: &str = "/persist/src";
const UPSTREAM: &str = "refs/asta/upstream";
const PRE_TAG: &str = "asta/pre-upgrade";
const NAMESPACE: &str = "asta-update";
/// Boot images built here (boot/build.sh): the work folder and the image.
const BOOT_WORK: &str = "/persist/build/boot";
const BOOT_OUT: &str = "/persist/build/linux.efi";
const DOWNLOADS: &str = "/persist/build/dl";
const TARGET: &str = "/persist/build/target";
const TRIPLE: &str = "x86_64-unknown-linux-musl";
const SMALL: u64 = 65536;
/// The files a bundle has, with the most each may be.
const FILES: &[(&str, u64)] = &[("src.tar.zst", 64 << 20), ("linux.efi", 128 << 20)];

type R<T> = Result<T, String>;

pub fn main(args: &[&str]) -> R<u8> {
    let yes = args.contains(&"--yes");
    let release_image = args.contains(&"--release-image");
    let rest: Vec<&str> = args.iter().copied().filter(|a| *a != "--yes" && *a != "--release-image").collect();
    match rest.as_slice() {
        [] => start(None, yes, release_image),
        ["--from", dir] => start(Some(dir), yes, release_image),
        ["--continue"] => resume(yes, release_image),
        ["--local"] => local("", yes),
        ["--local", "-m", message] => local(message, yes),
        ["--build-boot", version_file] => {
            need_root()?;
            build_boot(version_file).map(|()| 0)
        }
        ["--status"] => status(),
        ["--token"] => save_token().map(|()| 0),
        ["--reboot"] => clean_reboot(),
        ["--commit", n] => commit(num(n)?),
        ["--abort", n, why] => abort(num(n)?, why),
        ["--boot-failed"] => boot_failed(),
        ["--in-seed", fp, "--", program, rest @ ..] => {
            need_root()?;
            crate::seed::run_in(fp, program, rest)
        }
        _ => Err("usage: asta upgrade [--yes] [--release-image] | --from DIR [--yes] | --continue [--yes] | --local [-m MSG] [--yes] | --status | --token | --reboot".into()),
    }
}

fn num(s: &str) -> R<u32> {
    s.parse().map_err(|_bad| format!("not a number: {}", s))
}

fn need_root() -> R<()> {
    if fs::metadata("/proc/self").map(|m| m.uid()).unwrap_or(1) != 0 {
        return Err("asta upgrade needs root".into());
    }
    Ok(())
}

pub(crate) fn read(path: &str) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

/// `key value` lines.
pub(crate) fn field(text: &str, key: &str) -> Option<String> {
    text.lines().find_map(|l| l.strip_prefix(key).and_then(|v| v.strip_prefix(' ')).map(|v| v.trim().to_string()))
}

fn git(args: &[&str]) -> R<String> {
    let out = Command::new("/usr/bin/git")
        .args(["-C", SRC, "-c", "user.name=asta", "-c", "user.email=asta@localhost"])
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("git: {}", e))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        Err(format!("git {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim()))
    }
}

/// A root-only directory (made if missing).
pub(crate) fn private_dir(path: &str) -> R<()> {
    fs::DirBuilder::new().recursive(true).mode(0o700).create(path).map_err(|e| format!("{}: {}", path, e))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|e| format!("{}: {}", path, e))
}

/// Write a file atomically (temporary file, then rename), and sync.
pub(crate) fn write_atomic(path: &str, data: &[u8], mode: u32) -> R<()> {
    let tmp = format!("{}.new", path);
    let _ = fs::remove_file(&tmp);
    let mut f = OpenOptions::new().write(true).create_new(true).mode(mode).open(&tmp).map_err(|e| format!("{}: {}", tmp, e))?;
    f.write_all(data).and_then(|()| f.sync_all()).map_err(|e| format!("{}: {}", tmp, e))?;
    fs::rename(&tmp, path).map_err(|e| format!("{}: {}", path, e))?;
    asta_sys::sync();
    Ok(())
}

fn set_result(text: &str) {
    let _ = private_dir(STATE);
    let _ = write_atomic(RESULT, text.as_bytes(), 0o600);
}

/// The outcome of the last upgrade, once: the console shows it at the next
/// session start.
pub fn take_result() -> Option<String> {
    let text = fs::read_to_string(RESULT).ok()?;
    let _ = fs::remove_file(RESULT);
    Some(text)
}

// ------------------------------------------------------------------ versions and the manifest

struct Version {
    number: u64,
    seed: String,
}

fn this_version() -> R<Version> {
    let text = fs::read_to_string(VERSION).map_err(|e| format!("{}: {} (this build predates upgrades)", VERSION, e))?;
    let number = field(&text, "version").and_then(|v| v.parse().ok()).ok_or("no version in /etc/asta/version")?;
    let seed = field(&text, "seed").ok_or("no seed fingerprint in /etc/asta/version")?;
    Ok(Version { number, seed })
}

struct Manifest {
    version: u64,
    commit: String,
    seed: String,
    files: Vec<(String, u64, String)>,
}

pub(crate) fn hex(s: &str, min: usize, max: usize) -> bool {
    (min..=max).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// The manifest's strict format: a fixed header, known lines only, every
/// field checked, each bundle file named exactly once.
fn parse_manifest(text: &str) -> R<Manifest> {
    let mut lines = text.lines();
    if lines.next() != Some("asta-update-manifest 1") {
        return Err("not an Asta update manifest (version 1)".into());
    }
    let (mut version, mut commit, mut seed, mut files) = (None, None, None, Vec::new());
    for line in lines {
        let parts: Vec<&str> = line.split(' ').collect();
        match parts.as_slice() {
            ["version", v] if v.len() <= 12 && v.bytes().all(|b| b.is_ascii_digit()) && version.is_none() => version = v.parse().ok(),
            ["commit", c] if hex(c, 7, 64) && commit.is_none() => commit = Some((*c).to_string()),
            ["seed", s] if hex(s, 64, 64) && seed.is_none() => seed = Some((*s).to_string()),
            ["file", name, size, sum] => {
                let cap = FILES.iter().find(|(n, _)| n == name).map(|(_, c)| *c).ok_or(format!("unknown file {:?} in the manifest", name))?;
                let size: u64 = size.parse().map_err(|_bad| "bad file size in the manifest".to_string())?;
                if size > cap || !hex(sum, 64, 64) || files.iter().any(|(n, _, _): &(String, u64, String)| n == name) {
                    return Err(format!("bad entry for {} in the manifest", name));
                }
                files.push(((*name).to_string(), size, (*sum).to_string()));
            }
            _ => return Err(format!("unexpected line in the manifest: {:?}", line.chars().take(80).collect::<String>())),
        }
    }
    if files.len() != FILES.len() {
        return Err("the manifest doesn't list every file".into());
    }
    Ok(Manifest {
        version: version.ok_or("no version in the manifest")?,
        commit: commit.ok_or("no commit in the manifest")?,
        seed: seed.ok_or("no seed in the manifest")?,
        files,
    })
}

/// Who may sign: /etc/asta/update-signers, plus, in an upgrade test only
/// (the host sets fw_cfg opt/asta/update-test), the test's own signer. The
/// hypervisor controls the VM anyway; nothing else can add a signer.
fn signers_file() -> R<String> {
    let test = fs::read_to_string("/sys/firmware/qemu_fw_cfg/by_name/opt/asta/update-test/raw").is_ok_and(|v| v.trim() == "1");
    let extra = fs::read_to_string("/sys/firmware/qemu_fw_cfg/by_name/opt/asta/update-signer/raw").ok().filter(|_| test);
    let Some(extra) = extra else { return Ok(SIGNERS.into()) };
    let path = format!("{}/signers", STATE);
    let mut text = read(SIGNERS);
    text.push_str(&format!("asta-update-publisher namespaces=\"{}\" {}\n", NAMESPACE, extra.trim()));
    write_atomic(&path, text.as_bytes(), 0o600)?;
    Ok(path)
}

/// Steps 2 and 3 on the bundle in INCOMING.
fn verify() -> R<Manifest> {
    let manifest = format!("{}/manifest.txt", INCOMING);
    let sig = format!("{}/manifest.txt.sig", INCOMING);
    let signers = signers_file()?;
    let out = Command::new("/usr/bin/ssh-keygen")
        .args(["-Y", "verify", "-f", &signers, "-I", "asta-update-publisher", "-n", NAMESPACE, "-s", &sig])
        .stdin(File::open(&manifest).map_err(|e| format!("{}: {}", manifest, e))?)
        .output()
        .map_err(|e| format!("ssh-keygen: {}", e))?;
    if !out.status.success() {
        return Err(format!("BAD SIGNATURE: refusing this update ({})", String::from_utf8_lossy(&out.stderr).trim()));
    }
    let m = parse_manifest(&read(&manifest))?;
    let here = this_version()?;
    if m.version <= here.number {
        return Err(format!("this is already version {}; the update is version {} (nothing newer)", here.number, m.version));
    }
    for (name, size, sum) in &m.files {
        let path = format!("{}/{}", INCOMING, name);
        let len = fs::metadata(&path).map(|md| md.len()).map_err(|e| format!("{}: {}", path, e))?;
        let got = crate::agents::run(Command::new("/usr/bin/sha256sum").arg(&path), "sha256sum")?;
        if len != *size || got.split_whitespace().next() != Some(sum.as_str()) {
            return Err(format!("{} doesn't match the signed manifest: refusing this update", name));
        }
    }
    Ok(m)
}

// ------------------------------------------------------------------ fetching

/// Copy a file in, at most `cap` bytes, never through a symlink.
pub(crate) fn copy_capped(from: &str, to: &str, cap: u64) -> R<()> {
    const O_NOFOLLOW: i32 = 0o400_000;
    let src = OpenOptions::new().read(true).custom_flags(O_NOFOLLOW).open(from).map_err(|e| format!("{}: {}", from, e))?;
    if !src.metadata().map(|m| m.is_file()).unwrap_or(false) {
        return Err(format!("{} isn't a regular file", from));
    }
    let mut dst = OpenOptions::new().write(true).create_new(true).mode(0o600).open(to).map_err(|e| format!("{}: {}", to, e))?;
    let n = std::io::copy(&mut src.take(cap.saturating_add(1)), &mut dst).map_err(|e| format!("{}: {}", to, e))?;
    if n > cap {
        return Err(format!("{} is larger than {} bytes", from, cap));
    }
    Ok(())
}

fn fresh_incoming() -> R<()> {
    private_dir(STATE)?;
    if fs::symlink_metadata(INCOMING).is_ok() {
        fs::remove_dir_all(INCOMING).map_err(|e| format!("{}: {}", INCOMING, e))?;
    }
    private_dir(INCOMING)
}

fn fetch_dir(dir: &str) -> R<()> {
    fresh_incoming()?;
    for (name, cap) in [("manifest.txt", SMALL), ("manifest.txt.sig", SMALL)].into_iter().chain(FILES.iter().copied()) {
        copy_capped(&format!("{}/{}", dir.trim_end_matches('/'), name), &format!("{}/{}", INCOMING, name), cap)?;
    }
    Ok(())
}

fn valid_token(t: &str) -> bool {
    (20..=255).contains(&t.len()) && t.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

pub(crate) fn load_token() -> Option<String> {
    const O_NOFOLLOW: i32 = 0o400_000;
    let f = OpenOptions::new().read(true).custom_flags(O_NOFOLLOW).open(TOKEN).ok()?;
    let m = f.metadata().ok()?;
    if !m.is_file() || m.uid() != 0 || m.mode() & 0o077 != 0 {
        return None;
    }
    let mut s = String::new();
    f.take(512).read_to_string(&mut s).ok()?;
    let t = s.trim().to_string();
    valid_token(&t).then_some(t)
}

/// Ask for a GitHub token on the terminal (not echoed), keep it root-only.
fn save_token() -> R<()> {
    need_root()?;
    let mut tty = OpenOptions::new().read(true).write(true).open("/dev/tty").map_err(|_none| "no terminal to ask for a token on; run asta upgrade --token in a console".to_string())?;
    let _ = tty.write_all(b"A GitHub token that can read this repository's releases: a fine-grained token,\r\nfor this one repository, with read-only Contents (github.com/settings/tokens).\r\nIt's kept on this machine, readable by root only.\r\nToken (not shown; Enter to cancel): ");
    let fd = std::os::fd::AsFd::as_fd(&tty).try_clone_to_owned().map_err(|e| e.to_string())?;
    let saved = asta_sys::termios(std::os::fd::AsFd::as_fd(&fd)).ok();
    if let Some(t) = saved {
        let mut quiet = t;
        quiet.lflag &= !asta_sys::ECHO;
        let _ = asta_sys::set_termios(std::os::fd::AsFd::as_fd(&fd), &quiet);
    }
    let mut buf = [0u8; 512];
    let n = tty.read(&mut buf).unwrap_or(0);
    if let Some(t) = saved {
        let _ = asta_sys::set_termios(std::os::fd::AsFd::as_fd(&fd), &t);
    }
    let _ = tty.write_all(b"\r\n");
    let token = String::from_utf8_lossy(buf.get(..n).unwrap_or(&[])).trim().to_string();
    if token.is_empty() {
        return Err("no token given".into());
    }
    if !valid_token(&token) {
        return Err("that doesn't look like a GitHub token".into());
    }
    private_dir("/persist/asta")?;
    fs::set_permissions("/persist/asta", fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
    write_atomic(TOKEN, format!("{}\n", token).as_bytes(), 0o600)?;
    let _ = tty.write_all(b"Saved.\r\n");
    Ok(())
}

/// curl with the token (from a private config file, never the command line).
pub(crate) fn curl(url: &str, accept: &str, out: &str, cap: u64, token: Option<&str>) -> R<u16> {
    let conf = format!("{}/curl.conf", STATE);
    let mut text = format!("header = \"Accept: {}\"\nheader = \"User-Agent: asta-upgrade\"\n", accept);
    if let Some(t) = token {
        text.push_str(&format!("header = \"Authorization: Bearer {}\"\n", t));
    }
    write_atomic(&conf, text.as_bytes(), 0o600)?;
    let mut cmd = Command::new("/usr/bin/curl");
    cmd.args(["-sS", "-L", "--proto", "=https", "--proto-redir", "=https", "--max-filesize", &cap.to_string(), "-K", &conf, "-o", out, "-w", "%{http_code}", url])
        .stdin(Stdio::null());
    crate::agents::download_env(&mut cmd)?;
    let result = cmd.output().map_err(|e| format!("curl: {}", e));
    let _ = fs::remove_file(&conf);
    let output = result?;
    let code: u16 = String::from_utf8_lossy(&output.stdout).trim().parse().unwrap_or(0);
    if code == 0 {
        return Err(format!("can't reach GitHub: {}", String::from_utf8_lossy(&output.stderr).trim()));
    }
    Ok(code)
}

/// The GitHub repository releases come from (/etc/asta/update.conf).
pub(crate) fn repo() -> R<String> {
    field(&read(CONF), "repo").filter(|r| r.split('/').count() == 2 && r.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_./".contains(&b))).ok_or(format!("no repository in {}", CONF))
}

/// The newest asta-update-vN release: download its files into INCOMING.
fn fetch_github() -> R<()> {
    fresh_incoming()?;
    let repo = repo()?;
    let list = format!("{}/releases.json", STATE);
    let url = format!("https://api.github.com/repos/{}/releases?per_page=30", repo);
    let mut token = load_token();
    let mut code = curl(&url, "application/vnd.github+json", &list, 4 << 20, token.as_deref())?;
    if (code == 404 || code == 401) && token.is_none() {
        println!("{} is private (or not there): a token is needed.", repo);
        save_token()?;
        token = load_token();
        code = curl(&url, "application/vnd.github+json", &list, 4 << 20, token.as_deref())?;
    }
    if code != 200 {
        return Err(format!("GitHub answered {} for {}'s releases{}", code, repo, if code == 401 || code == 404 { " (check the token: asta upgrade --token)" } else { "" }));
    }
    let json = agent_core::json::Json::parse(&read(&list))?;
    let _ = fs::remove_file(&list);
    let newest = json
        .as_arr()
        .ok_or("unexpected answer from GitHub")?
        .iter()
        .filter(|r| r.get("draft").and_then(|d| d.as_f64()).is_none())
        .filter_map(|r| {
            let tag = r.str("tag_name")?;
            let n: u64 = tag.strip_prefix("asta-update-v")?.parse().ok()?;
            Some((n, r))
        })
        .max_by_key(|(n, _)| *n)
        .ok_or(format!("{} has no Asta updates (asta-update-vN releases) yet", repo))?;
    println!("newest update: version {}", newest.0);
    let assets = newest.1.get("assets").and_then(|a| a.as_arr()).ok_or("the release has no files")?;
    for (name, cap) in [("manifest.txt", SMALL), ("manifest.txt.sig", SMALL)].into_iter().chain(FILES.iter().copied()) {
        let api = assets
            .iter()
            .find(|a| a.str("name") == Some(name))
            .and_then(|a| a.str("url"))
            .filter(|u| u.starts_with("https://api.github.com/"))
            .ok_or(format!("the release has no {}", name))?;
        let out = format!("{}/{}", INCOMING, name);
        let code = curl(api, "application/octet-stream", &out, cap, token.as_deref())?;
        if code != 200 {
            return Err(format!("downloading {} failed (HTTP {})", name, code));
        }
        println!("  {} ({} KB)", name, fs::metadata(&out).map(|m| m.len() >> 10).unwrap_or(0));
    }
    Ok(())
}

// ------------------------------------------------------------------ the upgrade

/// What can stop an upgrade before it starts.
fn preconditions(allow_dirty: bool) -> R<()> {
    need_root()?;
    if fs::metadata("/run/asta-live").is_ok() {
        return Err("this is the live system: install it first (asta install)".into());
    }
    if fs::metadata(ESP).is_err() || fs::metadata(KERNEL).is_err() {
        return Err("no Asta boot partition mounted on /boot".into());
    }
    if fs::metadata(UPGRADE_TXT).is_ok() {
        return Err("an upgrade is already staged: restart to start it (asta upgrade --reboot)".into());
    }
    let probation = fs::read_dir("/persist/generations").map(|d| d.flatten().any(|e| read(&format!("{}/status", e.path().display())).trim() == "probation")).unwrap_or(false);
    if probation {
        return Err("a generation is on probation: gen confirm or gen reject it first".into());
    }
    if !allow_dirty && !git(&["status", "--porcelain"])?.is_empty() {
        return Err("/src has uncommitted changes: commit them (or gen build) first".into());
    }
    if fs::metadata(format!("{}/.git/MERGE_HEAD", SRC)).is_ok() {
        return Err("/src is in the middle of a merge: finish it, or asta upgrade --continue".into());
    }
    let df = crate::agents::run(Command::new("/usr/bin/df").args(["-Pk", "/persist"]), "df")?;
    let free_kb: u64 = df.lines().nth(1).and_then(|l| l.split_whitespace().nth(3)).and_then(|v| v.parse().ok()).unwrap_or(0);
    if free_kb < 1024 * 1024 {
        return Err("less than 1 GB free on /persist (gen gc frees old generations)".into());
    }
    let boot = crate::agents::run(Command::new("/usr/bin/df").args(["-Pk", "/boot"]), "df")?;
    let boot_free: u64 = boot.lines().nth(1).and_then(|l| l.split_whitespace().nth(3)).and_then(|v| v.parse().ok()).unwrap_or(0);
    if boot_free < 64 * 1024 {
        return Err("less than 64 MB free on the boot partition".into());
    }
    Ok(())
}

fn start(from: Option<&str>, yes: bool, release_image: bool) -> R<u8> {
    preconditions(false)?;
    if fs::metadata(PENDING).is_ok() {
        return Err("an upgrade is in progress: asta upgrade --status (or --continue)".into());
    }
    match from {
        Some(dir) => fetch_dir(dir)?,
        None => fetch_github()?,
    }
    let m = verify()?;
    let here = this_version()?;
    println!("Upgrading from version {} to version {} (upstream commit {}).", here.number, m.version, m.commit.get(..12).unwrap_or(&m.commit));
    // A newer seed: fetched, checked and unpacked before /src changes at all.
    if m.seed != here.seed {
        crate::seed::ensure(&m.seed, from)?;
    }
    merge(&m, yes, release_image)
}

/// Step 4: the new source onto the vendor branch, merged into main.
fn merge(m: &Manifest, yes: bool, release_image: bool) -> R<u8> {
    let head = git(&["rev-parse", "HEAD"])?;
    let before = match git(&["rev-parse", "--verify", "-q", UPSTREAM]) {
        Ok(r) if !r.is_empty() => r,
        // Installs made before the vendor branch: the factory commit is it.
        _ => git(&["rev-list", "--max-parents=0", "HEAD"])?.lines().last().ok_or("no first commit in /src")?.to_string(),
    };
    git(&["tag", "-f", PRE_TAG, &head])?;
    let pending = format!("stage merging\nversion {}\nupstream-before {}\npre-upgrade {}\nseed-before {}\n", m.version, before, head, this_version()?.seed);
    write_atomic(PENDING, pending.as_bytes(), 0o600)?;
    // The release's tree, as a commit on top of the previous release.
    let tree_dir = format!("{}/tree", STATE);
    if fs::symlink_metadata(&tree_dir).is_ok() {
        fs::remove_dir_all(&tree_dir).map_err(|e| e.to_string())?;
    }
    private_dir(&tree_dir)?;
    crate::agents::run(
        Command::new("/usr/bin/tar").args(["--zstd", "-xf", &format!("{}/src.tar.zst", INCOMING), "-C", &tree_dir, "--no-same-owner", "--no-same-permissions"]),
        "unpacking the source",
    )?;
    let index = format!("{}/index", STATE);
    let _ = fs::remove_file(&index);
    let git_tree = |args: &[&str]| -> R<String> {
        let out = Command::new("/usr/bin/git")
            .args(["--git-dir", &format!("{}/.git", SRC), "--work-tree", &tree_dir])
            .args(args)
            .env("GIT_INDEX_FILE", &index)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("git: {}", e))?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
        } else {
            Err(format!("git {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim()))
        }
    };
    git_tree(&["add", "-A"])?;
    let tree = git_tree(&["write-tree"])?;
    let _ = fs::remove_dir_all(&tree_dir);
    let _ = fs::remove_file(&index);
    let message = format!("Asta version {} (upstream commit {})", m.version, m.commit);
    let release = git(&["commit-tree", &tree, "-p", &before, "-m", &message])?;
    git(&["update-ref", UPSTREAM, &release])?;
    match git(&["merge", "--no-edit", "-m", &format!("Upgrade to Asta version {}", m.version), &release]) {
        Ok(_) => build_and_stage(yes, release_image),
        Err(e) => {
            let conflicts = git(&["diff", "--name-only", "--diff-filter=U"]).unwrap_or_default();
            if conflicts.is_empty() {
                let _ = git(&["merge", "--abort"]);
                undo_source();
                return Err(format!("merging the new source failed: {}", e));
            }
            println!("The new Asta source conflicts with changes made on this machine, in:");
            for f in conflicts.lines() {
                println!("  /src/{}", f);
            }
            println!("Resolve them in /src (keep both sides' intent; git add each file),");
            println!("then run: asta upgrade --continue --yes");
            println!("(A coding agent can do this: ask it to resolve the merge conflicts in /src");
            println!("and run asta upgrade --continue --yes. To give up: git -C /src merge --abort,");
            println!("then asta upgrade --continue, which cleans up.)");
            Ok(1)
        }
    }
}

/// After the person or agent resolved the conflicts (or gave up).
fn resume(yes: bool, release_image: bool) -> R<u8> {
    need_root()?;
    let p = read(PENDING);
    if field(&p, "stage").as_deref() != Some("merging") {
        return Err("no upgrade is waiting on a merge".into());
    }
    if fs::metadata(format!("{}/.git/MERGE_HEAD", SRC)).is_err() {
        // The merge was abandoned (merge --abort): undo the upgrade.
        if git(&["rev-parse", "HEAD"])? == field(&p, "pre-upgrade").unwrap_or_default() {
            undo_source();
            println!("The upgrade was abandoned; /src is as it was.");
            return Ok(0);
        }
        // Committed by hand: carry on.
    } else {
        let left = git(&["diff", "--name-only", "--diff-filter=U"])?;
        if !left.is_empty() {
            return Err(format!("still unresolved: {}", left.lines().collect::<Vec<_>>().join(", ")));
        }
        git(&["commit", "--no-edit"])?;
    }
    build_and_stage(yes, release_image)
}

/// Put /src and the vendor branch back as they were before this upgrade.
fn undo_source() {
    let p = read(PENDING);
    if let Some(pre) = field(&p, "pre-upgrade") {
        let clean = git(&["status", "--porcelain"]).map(|s| s.is_empty()).unwrap_or(false);
        let _ = git(&["merge", "--abort"]);
        if clean || fs::metadata(format!("{}/.git/MERGE_HEAD", SRC)).is_err() {
            let _ = git(&["reset", "-q", "--hard", &pre]);
        }
    }
    if let Some(before) = field(&p, "upstream-before") {
        let _ = git(&["update-ref", UPSTREAM, &before]);
    }
    let _ = fs::remove_file(PENDING);
    let _ = fs::remove_dir_all(INCOMING);
}

/// Steps 5 and 6: build the generation, stage the boot image, then restart.
fn build_and_stage(yes: bool, release_image: bool) -> R<u8> {
    let p = read(PENDING);
    let version = field(&p, "version").unwrap_or_default();
    // The bundle again: it must still be what was verified.
    let m = verify()?;
    if m.version.to_string() != version {
        return Err("the staged bundle changed".into());
    }
    let before: Vec<u32> = generations();
    println!("Building the merged source (gen build)...");
    // With a newer seed, gen builds with it on /usr (its own mount namespace).
    let mut gen = Command::new("/asta/gen");
    if m.seed != this_version()?.seed {
        if !crate::seed::ready(&m.seed) {
            undo_source();
            return Err("the update's seed isn't unpacked on this machine any more: the upgrade is undone; run asta upgrade again".into());
        }
        gen = Command::new("/asta/asta");
        gen.args(["upgrade", "--in-seed", &m.seed, "--", "/asta/gen"]);
    }
    let st = gen.args(["build", "-m", &format!("Upgrade to Asta version {}", version)]).status().map_err(|e| format!("gen: {}", e))?;
    let new = generations().into_iter().filter(|g| !before.contains(g)).max();
    let Some(n) = new.filter(|_| st.success()) else {
        undo_source();
        return Err("gen build failed: the upgrade is undone (/src is as it was)".into());
    };
    // The release's boot image, unless this machine changed the system's
    // source (outside prompt packages): then the boot image is built here
    // from the merged source, so the trusted core keeps those changes.
    let mut image = format!("{}/linux.efi", INCOMING);
    let changed = local_changes();
    if !changed.is_empty() && !release_image {
        println!("This machine changed the system source ({}), so the boot image is built here from the merged source.", summarize(&changed));
        let head = git(&["rev-parse", "HEAD"])?;
        let vfile = version_file(&m.version.to_string(), &head, &m.seed, n)?;
        let mut cmd = Command::new("/asta/asta");
        if m.seed != this_version()?.seed {
            cmd.args(["upgrade", "--in-seed", &m.seed, "--", "/asta/asta"]);
        }
        let ok = cmd.args(["upgrade", "--build-boot", &vfile]).status().map(|s| s.success()).unwrap_or(false);
        if !ok {
            undo_source();
            return Err("building the boot image here failed, so the upgrade is undone (/src is as it was). To upgrade with the release's boot image instead (this machine's changes then stay in its generations, not in the trusted core): asta upgrade --release-image".into());
        }
        image = BOOT_OUT.to_string();
    }
    let keep: String = p.lines().filter(|l| l.starts_with("upstream-before ") || l.starts_with("pre-upgrade ") || l.starts_with("seed-before ")).map(|l| format!("{}\n", l)).collect();
    stage(&image, n, &format!("stage staged\nversion {}\ngeneration {}\n{}", version, n, keep))?;
    let _ = fs::remove_dir_all(INCOMING);
    println!("Version {} is ready (generation {}). It starts at the next restart, on probation:", version, n);
    println!("if it doesn't come up, or its checks fail, this version comes back by itself.");
    if yes {
        return clean_reboot();
    }
    println!("Restart when you're ready: asta upgrade --reboot (or the console menu: m, then r).");
    Ok(0)
}

/// The boot image next to the current one, the pending state, then the
/// state file AstaBoot reads, last.
fn stage(image: &str, n: u32, pending: &str) -> R<()> {
    let tmp = format!("{}.new", NEXT);
    let _ = fs::remove_file(&tmp);
    copy_capped(image, &tmp, 128 << 20)?;
    fs::rename(&tmp, NEXT).map_err(|e| format!("{}: {}", NEXT, e))?;
    asta_sys::sync();
    write_atomic(PENDING, pending.as_bytes(), 0o600)?;
    write_atomic(UPGRADE_TXT, format!("asta-upgrade 1 generation {:010} tries 2\n", n).as_bytes(), 0o644)
}

/// Files this machine changed relative to the release (the vendor branch),
/// prompt packages and the spec aside: they're not in the boot image.
fn local_changes() -> Vec<String> {
    git(&["diff", "--name-only", UPSTREAM, "HEAD"]).unwrap_or_default().lines().filter(|f| !f.starts_with("pkgs/") && *f != "system.spec").map(str::to_string).collect()
}

fn summarize(files: &[String]) -> String {
    let mut top: Vec<&str> = files.iter().map(|f| f.split('/').next().unwrap_or(f)).collect();
    top.dedup();
    let shown: Vec<&str> = top.iter().take(4).copied().collect();
    format!("{}{}", shown.join(", "), if top.len() > 4 { ", ..." } else { "" })
}

/// /etc/asta/version for a boot image built here.
fn version_file(version: &str, commit: &str, seed: &str, generation: u32) -> R<String> {
    fs::DirBuilder::new().recursive(true).mode(0o755).create(BOOT_WORK).map_err(|e| format!("{}: {}", BOOT_WORK, e))?;
    let path = format!("{}/version", BOOT_WORK);
    write_atomic(&path, format!("version {}\ncommit {}\nseed {}\nbuilt-here generation {}\n", version, commit, seed, generation).as_bytes(), 0o644)?;
    Ok(path)
}

/// `asta upgrade --build-boot VERSION_FILE`: the boot image from /src, into
/// /persist/build/linux.efi: the workspace's programs (release, static), then
/// boot/build.sh (the kernel, with the initramfs).
fn build_boot(version_file: &str) -> R<()> {
    println!("== building the workspace (the trusted core and its programs)");
    let st = Command::new("/usr/bin/cargo")
        .args(["build", "--release", "--offline", "--quiet", "--target", TRIPLE, "--workspace"])
        .current_dir(SRC)
        .env("CARGO_TARGET_DIR", TARGET)
        .env("PATH", "/usr/bin")
        .status()
        .map_err(|e| format!("cargo: {}", e))?;
    if !st.success() {
        return Err("building the workspace failed (see above)".into());
    }
    let tarball = kernel_source()?;
    let bin = format!("{}/{}/release", TARGET, TRIPLE);
    let st = Command::new("/usr/bin/bash")
        .args([&format!("{}/boot/build.sh", SRC), &bin, version_file, &tarball, BOOT_WORK, BOOT_OUT])
        .env("PATH", "/usr/bin")
        .status()
        .map_err(|e| format!("bash: {}", e))?;
    if !st.success() {
        return Err("building the boot image failed (boot/build.sh, see above)".into());
    }
    Ok(())
}

/// The kernel source boot/versions.env pins: downloaded once (kernel.org),
/// checked by its SHA-256 here and again by boot/build.sh.
fn kernel_source() -> R<String> {
    let env = read(&format!("{}/boot/versions.env", SRC));
    let value = |k: &str| env.lines().find_map(|l| l.strip_prefix(k).and_then(|v| v.strip_prefix('='))).map(|v| v.trim().trim_matches('"').to_string());
    let version = value("KERNEL_VERSION").filter(|v| !v.is_empty() && v.len() < 40 && v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')).ok_or("no KERNEL_VERSION in /src/boot/versions.env")?;
    let url = value("KERNEL_URL").filter(|u| u.starts_with("https://") && u.len() < 300 && u.bytes().all(|b| b.is_ascii_graphic())).ok_or("no https KERNEL_URL in /src/boot/versions.env")?;
    let sum = value("KERNEL_SHA256").filter(|s| hex(s, 64, 64)).ok_or("no KERNEL_SHA256 in /src/boot/versions.env")?;
    let path = format!("{}/linux-{}.tar.xz", DOWNLOADS, version);
    let matches = |p: &str| crate::agents::run(Command::new("/usr/bin/sha256sum").arg(p), "sha256sum").is_ok_and(|o| o.split_whitespace().next() == Some(sum.as_str()));
    if fs::metadata(&path).is_ok() && matches(&path) {
        return Ok(path);
    }
    fs::DirBuilder::new().recursive(true).mode(0o755).create(DOWNLOADS).map_err(|e| format!("{}: {}", DOWNLOADS, e))?;
    private_dir(STATE)?;
    println!("== downloading linux {} ({})", version, url);
    let part = format!("{}.part", path);
    let _ = fs::remove_file(&part);
    let code = curl(&url, "application/octet-stream", &part, 1 << 30, None)?;
    if code != 200 || !matches(&part) {
        let _ = fs::remove_file(&part);
        return Err(format!("downloading the kernel source failed (HTTP {}, or it doesn't match boot/versions.env's SHA-256)", code));
    }
    fs::rename(&part, &path).map_err(|e| format!("{}: {}", path, e))?;
    Ok(path)
}

/// `asta upgrade --local` (gen build --boot): a generation and a boot image
/// built from /src as it is here, staged like an upgrade: the next restart
/// tries it on probation, and if it doesn't start or isn't kept, the old one
/// comes back and /src goes back (the attempt kept on failed/gen-N).
fn local(message: &str, yes: bool) -> R<u8> {
    preconditions(true)?;
    if fs::metadata(PENDING).is_ok() {
        return Err("an upgrade is in progress: asta upgrade --status".into());
    }
    let here = this_version()?;
    let pre = git(&["rev-parse", "HEAD"])?;
    let before = generations();
    let mut gen = Command::new("/asta/gen");
    gen.arg("build");
    if !message.is_empty() {
        gen.args(["-m", message]);
    }
    let st = gen.status().map_err(|e| format!("gen: {}", e))?;
    let Some(n) = generations().into_iter().filter(|g| !before.contains(g)).max().filter(|_| st.success()) else {
        return Err("gen build failed: nothing changed".into());
    };
    let head = git(&["rev-parse", "HEAD"])?;
    let vfile = version_file(&here.number.to_string(), &head, &here.seed, n)?;
    println!("Building the boot image from /src (the workspace, then the kernel: a while the first time)...");
    build_boot(&vfile).map_err(|e| format!("{}; generation {} is built but not in use: fix /src and run gen build --boot again", e, n))?;
    stage(BOOT_OUT, n, &format!("stage staged\nversion {}\ngeneration {}\nlocal 1\npre-upgrade {}\nseed-before {}\n", here.number, n, pre, here.seed))?;
    println!("The new boot image (generation {}) is ready. It starts at the next restart, on probation:", n);
    println!("if it doesn't come up, or isn't kept, the current one comes back by itself.");
    if yes {
        return clean_reboot();
    }
    println!("Restart when you're ready: asta upgrade --reboot");
    Ok(0)
}

/// A boot image built here that failed: keep the attempt on a branch
/// before /src goes back.
fn keep_failed_attempt(p: &str) {
    if field(p, "local").is_some() {
        if let Some(n) = field(p, "generation") {
            let _ = git(&["branch", "-f", &format!("failed/gen-{}", n), "HEAD"]);
        }
    }
}

fn generations() -> Vec<u32> {
    fs::read_dir("/persist/generations").map(|d| d.flatten().filter_map(|e| e.file_name().to_str().and_then(|n| n.parse().ok())).collect()).unwrap_or_default()
}

/// Stop everything, sync, restart: init does it (its control pipe), since
/// this process belongs to a terminal session that dies with everything else.
fn clean_reboot() -> R<u8> {
    need_root()?;
    println!("Restarting...");
    let _ = std::io::stdout().flush();
    const O_NONBLOCK: i32 = 0o4000;
    if let Ok(mut ctl) = OpenOptions::new().write(true).custom_flags(O_NONBLOCK).open("/run/asta/init.ctl") {
        if ctl.write_all(b"restart\n").is_ok() {
            // init stops everything, this included.
            loop {
                std::thread::sleep(std::time::Duration::from_secs(60));
            }
        }
    }
    // An init without the control pipe: do it here, out of reach of the
    // terminal's hangup.
    let _ = asta_sys::ignore_hangup();
    let _ = asta_sys::kill_all(asta_sys::SIGTERM);
    std::thread::sleep(std::time::Duration::from_secs(3));
    let _ = asta_sys::kill_all(asta_sys::SIGKILL);
    asta_sys::sync();
    Err(format!("restart refused: {}", asta_sys::reboot(asta_sys::RESTART)))
}

/// The pending upgrade's generation, if `n` is it.
fn pending_for(n: u32) -> Option<String> {
    let p = read(PENDING);
    (field(&p, "generation").and_then(|g| g.parse::<u32>().ok()) == Some(n)).then_some(p)
}

/// gen keep: the upgrade's generation was confirmed. The new boot image
/// becomes the boot image (the old one stays as linux.prev.efi).
fn commit(n: u32) -> R<u8> {
    need_root()?;
    let Some(p) = pending_for(n) else { return Ok(0) };
    let version = field(&p, "version").unwrap_or_default();
    if fs::metadata(NEXT).is_ok() {
        let _ = fs::remove_file(PREVIOUS);
        fs::rename(KERNEL, PREVIOUS).map_err(|e| format!("{}: {}", KERNEL, e))?;
        fs::rename(NEXT, KERNEL).map_err(|e| format!("{}: {}", NEXT, e))?;
        // The new boot image starts with all its tries (see AstaBoot).
        let _ = fs::write(format!("{}/boot.txt", ESP), "asta-boot 1 tries 3\n");
    }
    let _ = fs::remove_file(UPGRADE_TXT);
    asta_sys::sync();
    let _ = git(&["tag", "-d", PRE_TAG]);
    let _ = fs::remove_file(PENDING);
    // Seeds neither boot image needs (this one, and linux.prev.efi's).
    let keep: Vec<String> = [this_version().ok().map(|v| v.seed), field(&p, "seed-before")].into_iter().flatten().collect();
    crate::seed::gc(&keep);
    if field(&p, "local").is_some() {
        set_result(&format!("The boot image built here (generation {}) is now the boot image.\n", n));
        println!("the boot image built here (generation {}) is now the boot image", n);
    } else {
        set_result(&format!("Asta was upgraded to version {} (generation {}).\n", version, n));
        println!("upgrade to version {} done", version);
    }
    Ok(0)
}

/// gen roll_back: the upgrade's generation failed. Put back the boot image
/// state, /src and the vendor branch, and restart into the old version.
fn abort(n: u32, why: &str) -> R<u8> {
    need_root()?;
    let Some(p) = pending_for(n) else { return Ok(0) };
    let version = field(&p, "version").unwrap_or_default();
    let _ = fs::remove_file(UPGRADE_TXT);
    let _ = fs::remove_file(NEXT);
    asta_sys::sync();
    keep_failed_attempt(&p);
    undo_source();
    let _ = git(&["tag", "-d", PRE_TAG]);
    let why: String = why.chars().filter(|c| !c.is_control()).take(300).collect();
    if field(&p, "local").is_some() {
        set_result(&format!("The boot image built here (generation {}) was rolled back: {}. /src is back as it was; the attempt is on the branch failed/gen-{}.\n", n, why, n));
    } else {
        set_result(&format!("The upgrade to version {} was rolled back: {}.\n", version, why));
    }
    // The running kernel and core are the new ones: restart into the old.
    if fs::read_to_string("/proc/cmdline").unwrap_or_default().split_whitespace().any(|w| w.starts_with("asta.upgrade=")) {
        return clean_reboot();
    }
    Ok(0)
}

/// init, after AstaBoot booted the old image because the new one didn't start.
fn boot_failed() -> R<u8> {
    need_root()?;
    let p = read(PENDING);
    let version = field(&p, "version").unwrap_or_default();
    if let Some(n) = field(&p, "generation") {
        let status = format!("/persist/generations/{}/status", n);
        if read(&status).trim() == "built" {
            let _ = fs::write(&status, "failed: the upgraded system didn't start\n");
        }
    }
    let _ = fs::remove_file(UPGRADE_TXT);
    let _ = fs::remove_file(NEXT);
    asta_sys::sync();
    if !p.is_empty() {
        keep_failed_attempt(&p);
        undo_source();
        let _ = git(&["tag", "-d", PRE_TAG]);
        if field(&p, "local").is_some() {
            let n = field(&p, "generation").unwrap_or_default();
            set_result(&format!("The boot image built here (generation {}) didn't start, so this is still the previous one. /src is back as it was; the attempt is on the branch failed/gen-{}.\n", n, n));
        } else {
            set_result(&format!("The upgrade to version {} didn't start, so this is still the previous version.\n", version));
        }
    }
    Ok(0)
}

fn status() -> R<u8> {
    match this_version() {
        Ok(v) => println!("Asta version {} (built for seed {}; /usr is seed {})", v.number, v.seed.get(..16).unwrap_or(&v.seed), crate::seed::describe()),
        Err(e) => println!("{}", e),
    }
    let p = read(PENDING);
    match field(&p, "stage").as_deref() {
        Some("merging") => println!("upgrading to version {}: waiting for the merge in /src (asta upgrade --continue)", field(&p, "version").unwrap_or_default()),
        Some("staged") => println!(
            "{}: generation {} {}",
            if field(&p, "local").is_some() { "a boot image built here".to_string() } else { format!("upgrading to version {}", field(&p, "version").unwrap_or_default()) },
            field(&p, "generation").unwrap_or_default(),
            if fs::read_to_string("/proc/cmdline").unwrap_or_default().contains("asta.upgrade=") { "is on probation" } else { "starts at the next restart" }
        ),
        _ => println!("no upgrade in progress"),
    }
    if let Ok(r) = fs::read_to_string(RESULT) {
        print!("last upgrade: {}", r);
    }
    Ok(0)
}
