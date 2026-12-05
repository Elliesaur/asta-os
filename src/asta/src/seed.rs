//! Newer seeds for upgrades. The seed is /usr: compilers, Rust, tools and
//! libraries, built on the host (seed/build.sh) and named by a fingerprint of
//! its recipes. An install's first seed is its seed partition. An upgrade
//! built against another seed brings it along:
//!
//! 1. the signed seed release for that exact fingerprint (GitHub release
//!    seed-<first 16>, made by seed/cache.sh; or DIR/seed/ for --from DIR):
//!    its manifest is checked against /etc/asta/seed-signers (namespace
//!    asta-seed), must name the full fingerprint, and lists the parts with
//!    their sizes and SHA-256;
//! 2. the parts are downloaded and checked, then unpacked (at most 8 GiB)
//!    into /persist/seeds/.tmp-<fp>; no devices, FIFOs, sockets, setuid or
//!    setgid files, absolute symlinks or symlinks out of the tree;
//! 3. only then renamed to /persist/seeds/<fp>.
//!
//! The upgrade's generation is built with the new seed on /usr in a private
//! mount namespace (`asta upgrade --in-seed FP -- /asta/gen build ...`),
//! everything else keeps the running seed. init mounts the seed the boot
//! image was built for (/etc/asta/version) from /persist/seeds when it's
//! there, else the seed partition: the previous image, booted as a fallback,
//! gets the previous seed. When an upgrade is kept, seeds no image needs any
//! more are removed.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Component, Path};
use std::process::{Command, Stdio};

use crate::upgrade::{copy_capped, curl, load_token, private_dir, read, repo, write_atomic, STATE};

type R<T> = Result<T, String>;

pub const SEEDS: &str = "/persist/seeds";
const DOWNLOAD: &str = "/persist/asta/upgrade/seed";
const SIGNERS: &str = "/etc/asta/seed-signers";
const NAMESPACE: &str = "asta-seed";
const SMALL: u64 = 65536;
const MAX_UNPACKED: u64 = 8 << 30;
const MAX_PART: u64 = 2 << 30;
const MAX_PARTS: usize = 8;

pub fn valid(fp: &str) -> bool {
    fp.len() == 64 && fp.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn dir(fp: &str) -> String {
    format!("{}/{}", SEEDS, fp)
}

/// That seed is unpacked and complete.
pub fn ready(fp: &str) -> bool {
    valid(fp) && fs::metadata(format!("{}/usr/bin/bash", dir(fp))).is_ok()
}

struct Part {
    name: String,
    sum: String,
    size: u64,
}

/// The seed manifest's strict format (seed/cache.sh pack).
fn parse(text: &str, fp: &str) -> R<Vec<Part>> {
    let mut lines = text.lines();
    if lines.next() != Some("asta-seed-manifest 1") {
        return Err("not an Asta seed manifest (version 1)".into());
    }
    let (mut named, mut parts) = (false, Vec::<Part>::new());
    for line in lines {
        let f: Vec<&str> = line.split(' ').collect();
        match f.as_slice() {
            ["fingerprint", x] if !named => {
                if *x != fp {
                    return Err("the signed seed manifest is for another fingerprint: refusing it".into());
                }
                named = true;
            }
            ["built", _] => {}
            ["packages", names @ ..] if names.iter().all(|n| n.is_empty() || n.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')) => {}
            ["part", name, sum, size] => {
                let want = format!("asta-seed.tar.zst.part{:02}", parts.len());
                let size: u64 = size.parse().map_err(|_bad| "bad part size in the seed manifest".to_string())?;
                if *name != want || !crate::upgrade::hex(sum, 64, 64) || size > MAX_PART || parts.len() >= MAX_PARTS {
                    return Err(format!("bad part line in the seed manifest: {:?}", line.chars().take(80).collect::<String>()));
                }
                parts.push(Part { name: (*name).to_string(), sum: (*sum).to_string(), size });
            }
            _ => return Err(format!("unexpected line in the seed manifest: {:?}", line.chars().take(80).collect::<String>())),
        }
    }
    if !named || parts.is_empty() {
        return Err("the seed manifest has no fingerprint or no parts".into());
    }
    Ok(parts)
}

/// /etc/asta/seed-signers, plus, in an upgrade test only (fw_cfg
/// opt/asta/update-test, set by the host), the test's own signer.
fn signers() -> R<String> {
    let test = fs::read_to_string("/sys/firmware/qemu_fw_cfg/by_name/opt/asta/update-test/raw").is_ok_and(|v| v.trim() == "1");
    let extra = fs::read_to_string("/sys/firmware/qemu_fw_cfg/by_name/opt/asta/update-signer/raw").ok().filter(|_| test);
    let Some(extra) = extra else { return Ok(SIGNERS.into()) };
    let path = format!("{}/seed-signers", STATE);
    let mut text = read(SIGNERS);
    text.push_str(&format!("asta-seed-publisher namespaces=\"{}\" {}\n", NAMESPACE, extra.trim()));
    write_atomic(&path, text.as_bytes(), 0o600)?;
    Ok(path)
}

fn verify(fp: &str) -> R<Vec<Part>> {
    let manifest = format!("{}/manifest.txt", DOWNLOAD);
    let out = Command::new("/usr/bin/ssh-keygen")
        .args(["-Y", "verify", "-f", &signers()?, "-I", "asta-seed-publisher", "-n", NAMESPACE, "-s", &format!("{}.sig", manifest)])
        .stdin(File::open(&manifest).map_err(|e| format!("{}: {}", manifest, e))?)
        .output()
        .map_err(|e| format!("ssh-keygen: {}", e))?;
    if !out.status.success() {
        return Err(format!("BAD SIGNATURE on the seed: refusing it ({})", String::from_utf8_lossy(&out.stderr).trim()));
    }
    parse(&read(&manifest), fp)
}

/// Where the seed's files come from: a folder, or the GitHub release.
enum Source {
    Dir(String),
    GitHub { assets: Vec<(String, String)>, token: Option<String> },
}

impl Source {
    fn open(fp: &str, from: Option<&str>) -> R<Source> {
        if let Some(d) = from {
            return Ok(Source::Dir(format!("{}/seed", d.trim_end_matches('/'))));
        }
        let repo = repo()?;
        let tag = format!("seed-{}", fp.get(..16).unwrap_or(fp));
        let token = load_token();
        let list = format!("{}/release.json", DOWNLOAD);
        let code = curl(&format!("https://api.github.com/repos/{}/releases/tags/{}", repo, tag), "application/vnd.github+json", &list, 1 << 20, token.as_deref())?;
        if code != 200 {
            return Err(format!("{} has no seed release {} (GitHub answered {}): the publisher makes it with seed/cache.sh publish-github", repo, tag, code));
        }
        let json = agent_core::json::Json::parse(&read(&list))?;
        let _ = fs::remove_file(&list);
        let assets = json
            .get("assets")
            .and_then(|a| a.as_arr())
            .ok_or("the seed release has no files")?
            .iter()
            .filter_map(|a| Some((a.str("name")?.to_string(), a.str("url").filter(|u| u.starts_with("https://api.github.com/"))?.to_string())))
            .collect();
        Ok(Source::GitHub { assets, token })
    }

    fn get(&self, name: &str, cap: u64) -> R<()> {
        let out = format!("{}/{}", DOWNLOAD, name);
        let _ = fs::remove_file(&out);
        match self {
            Source::Dir(d) => copy_capped(&format!("{}/{}", d, name), &out, cap),
            Source::GitHub { assets, token } => {
                let url = assets.iter().find(|(n, _)| n == name).map(|(_, u)| u.as_str()).ok_or(format!("the seed release has no {}", name))?;
                let code = curl(url, "application/octet-stream", &out, cap, token.as_deref())?;
                if code != 200 {
                    return Err(format!("downloading {} failed (HTTP {})", name, code));
                }
                Ok(())
            }
        }
    }
}

fn free_bytes() -> u64 {
    let df = crate::agents::run(Command::new("/usr/bin/df").args(["-Pk", "/persist"]), "df").unwrap_or_default();
    df.lines().nth(1).and_then(|l| l.split_whitespace().nth(3)).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0).saturating_mul(1024)
}

/// Fetch, check and unpack seed `fp`, unless it's already here.
pub fn ensure(fp: &str, from: Option<&str>) -> R<()> {
    if !valid(fp) {
        return Err("the update names a malformed seed fingerprint".into());
    }
    if ready(fp) {
        println!("Its seed {} is already on this machine.", fp.get(..16).unwrap_or(fp));
        return Ok(());
    }
    println!("It needs a newer seed (/usr: compilers, tools, libraries): {}", fp.get(..16).unwrap_or(fp));
    if fs::symlink_metadata(DOWNLOAD).is_ok() {
        fs::remove_dir_all(DOWNLOAD).map_err(|e| format!("{}: {}", DOWNLOAD, e))?;
    }
    private_dir(DOWNLOAD)?;
    let result = fetch_and_unpack(fp, from);
    let _ = fs::remove_dir_all(DOWNLOAD);
    result
}

fn fetch_and_unpack(fp: &str, from: Option<&str>) -> R<()> {
    let source = Source::open(fp, from)?;
    source.get("manifest.txt", SMALL)?;
    source.get("manifest.txt.sig", SMALL)?;
    let parts = verify(fp)?;
    let packed: u64 = parts.iter().map(|p| p.size).sum();
    // The download, then the unpacked tree (about four times as big), and room to build.
    let need = packed.saturating_mul(5).saturating_add(1 << 30);
    let free = free_bytes();
    if free < need {
        return Err(format!(
            "the new seed needs about {} GB free on /persist; there's {} GB (gen gc frees old generations; after making the disk bigger, asta disk grow)",
            need.div_ceil(1 << 30),
            free >> 30
        ));
    }
    for p in &parts {
        println!("  downloading {} ({} MB)", p.name, p.size >> 20);
        source.get(&p.name, p.size)?;
        let path = format!("{}/{}", DOWNLOAD, p.name);
        let len = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let got = crate::agents::run(Command::new("/usr/bin/sha256sum").arg(&path), "sha256sum")?;
        if len != p.size || got.split_whitespace().next() != Some(p.sum.as_str()) {
            return Err(format!("{} doesn't match the signed seed manifest: refusing it", p.name));
        }
    }
    println!("  unpacking the seed (a few minutes)");
    let tmp = format!("{}/.tmp-{}", SEEDS, fp);
    let result = unpack(&parts, &tmp).and_then(|()| finish(fp, &tmp));
    if result.is_err() {
        let _ = fs::remove_dir_all(&tmp);
    }
    result
}

/// cat the parts | zstd -d | (counted here, at most 8 GiB) | tar -x.
fn unpack(parts: &[Part], tmp: &str) -> R<()> {
    fs::DirBuilder::new().recursive(true).mode(0o755).create(SEEDS).map_err(|e| format!("{}: {}", SEEDS, e))?;
    if fs::symlink_metadata(tmp).is_ok() {
        fs::remove_dir_all(tmp).map_err(|e| format!("{}: {}", tmp, e))?;
    }
    fs::DirBuilder::new().mode(0o700).create(tmp).map_err(|e| format!("{}: {}", tmp, e))?;
    let paths: Vec<String> = parts.iter().map(|p| format!("{}/{}", DOWNLOAD, p.name)).collect();
    let mut cat = Command::new("/usr/bin/cat").args(&paths).stdin(Stdio::null()).stdout(Stdio::piped()).spawn().map_err(|e| format!("cat: {}", e))?;
    let cat_out = cat.stdout.take().ok_or("cat: no output")?;
    let mut zstd = Command::new("/usr/bin/zstd").args(["-d", "-c", "-q"]).stdin(cat_out).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().map_err(|e| format!("zstd: {}", e))?;
    let errors = format!("{}/tar.err", DOWNLOAD);
    let mut tar = Command::new("/usr/bin/tar")
        .args(["-x", "-f", "-", "-C", tmp, "--no-same-owner", "--no-same-permissions"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(File::create(&errors).map_err(|e| e.to_string())?)
        .spawn()
        .map_err(|e| format!("tar: {}", e))?;
    let mut from = zstd.stdout.take().ok_or("zstd: no output")?;
    let mut to = tar.stdin.take().ok_or("tar: no input")?;
    let mut buf = vec![0u8; 1 << 20];
    let mut total: u64 = 0;
    let mut too_big = false;
    let mut broken = None;
    loop {
        let n = match from.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                broken = Some(format!("reading the seed: {}", e));
                break;
            }
        };
        total = total.saturating_add(n as u64);
        if total > MAX_UNPACKED {
            too_big = true;
            break;
        }
        if let Err(e) = to.write_all(buf.get(..n).unwrap_or(&[])) {
            broken = Some(format!("unpacking the seed: {}", e));
            break;
        }
    }
    drop(to);
    drop(from);
    if too_big || broken.is_some() {
        let _ = tar.kill();
        let _ = zstd.kill();
        let _ = cat.kill();
    }
    let tar_ok = tar.wait().map(|s| s.success()).unwrap_or(false);
    let zstd_ok = zstd.wait().map(|s| s.success()).unwrap_or(false);
    let cat_ok = cat.wait().map(|s| s.success()).unwrap_or(false);
    if too_big {
        return Err("the seed unpacks to more than 8 GiB: refusing it".into());
    }
    if let Some(e) = broken {
        return Err(format!("{} ({})", e, read(&errors).trim().lines().last().unwrap_or("")));
    }
    if !(tar_ok && zstd_ok && cat_ok) {
        return Err(format!("unpacking the seed failed: {}", read(&errors).trim().lines().last().unwrap_or("the archive is damaged")));
    }
    check_tree(Path::new(tmp))
}

/// Nothing a seed has any business containing; no write access for group or others.
fn check_tree(root: &Path) -> R<()> {
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((path, depth)) = stack.pop() {
        for entry in fs::read_dir(&path).map_err(|e| format!("{}: {}", path.display(), e))? {
            let entry = entry.map_err(|e| e.to_string())?;
            let p = entry.path();
            let meta = fs::symlink_metadata(&p).map_err(|e| format!("{}: {}", p.display(), e))?;
            let ft = meta.file_type();
            let shown = p.strip_prefix(root).unwrap_or(&p).display().to_string();
            if ft.is_symlink() {
                let target = fs::read_link(&p).map_err(|e| e.to_string())?;
                // Resolved by name from the link's folder, it must stay in the tree.
                let mut level = i64::try_from(depth).unwrap_or(i64::MAX);
                for c in target.components() {
                    match c {
                        Component::Normal(_) => level = level.saturating_add(1),
                        Component::ParentDir => level = level.saturating_sub(1),
                        Component::CurDir => {}
                        Component::RootDir | Component::Prefix(_) => return Err(format!("the seed has an absolute symlink ({}): refusing it", shown)),
                    }
                    if level < 0 {
                        return Err(format!("the seed has a symlink out of its tree ({}): refusing it", shown));
                    }
                }
                continue;
            }
            if ft.is_block_device() || ft.is_char_device() || ft.is_fifo() || ft.is_socket() {
                return Err(format!("the seed has a device, FIFO or socket ({}): refusing it", shown));
            }
            let mode = meta.permissions().mode();
            if mode & 0o6000 != 0 {
                return Err(format!("the seed has a setuid or setgid file ({}): refusing it", shown));
            }
            if mode & 0o022 != 0 {
                fs::set_permissions(&p, fs::Permissions::from_mode(mode & 0o7755)).map_err(|e| format!("{}: {}", shown, e))?;
            }
            if ft.is_dir() {
                stack.push((p, depth.saturating_add(1)));
            }
        }
    }
    Ok(())
}

fn finish(fp: &str, tmp: &str) -> R<()> {
    if fs::metadata(format!("{}/usr/bin/bash", tmp)).is_err() {
        return Err("the seed has no usr/bin/bash: refusing it".into());
    }
    let info = format!("{}/usr/share/asta", tmp);
    fs::DirBuilder::new().recursive(true).mode(0o755).create(&info).map_err(|e| e.to_string())?;
    fs::write(format!("{}/seed-fingerprint", info), format!("{}\n", fp)).map_err(|e| e.to_string())?;
    fs::set_permissions(tmp, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
    asta_sys::sync();
    fs::rename(tmp, dir(fp)).map_err(|e| format!("{}: {}", dir(fp), e))?;
    asta_sys::sync();
    println!("  seed {} is ready", fp.get(..16).unwrap_or(fp));
    Ok(())
}

/// `asta upgrade --in-seed FP -- /asta/gen ARGS...` (or `-- /asta/asta
/// upgrade --build-boot FILE`): with seed FP on /usr, in a mount namespace
/// of its own (nothing else sees it).
pub fn run_in(fp: &str, program: &str, args: &[&str]) -> R<u8> {
    let allowed = program == "/asta/gen" || (program == "/asta/asta" && args.get(..2) == Some(&["upgrade", "--build-boot"][..]));
    if !allowed {
        return Err("--in-seed runs gen, or asta upgrade --build-boot, only".into());
    }
    if !ready(fp) {
        return Err(format!("seed {} isn't on this machine", fp.get(..16).unwrap_or(fp)));
    }
    let usr = format!("{}/usr", dir(fp));
    asta_sys::unshare(asta_sys::CLONE_NEWNS).map_err(|e| format!("unshare: {}", e))?;
    asta_sys::mount("", "/", "", asta_sys::MS_REC | asta_sys::MS_PRIVATE, "").map_err(|e| format!("making mounts private: {}", e))?;
    asta_sys::mount(&usr, "/usr", "", asta_sys::MS_BIND, "").map_err(|e| format!("mounting the seed: {}", e))?;
    asta_sys::mount("", "/usr", "", asta_sys::MS_BIND | asta_sys::MS_REMOUNT | asta_sys::MS_RDONLY | asta_sys::MS_NODEV | asta_sys::MS_NOSUID, "").map_err(|e| format!("making the seed read-only: {}", e))?;
    let e = Command::new(program).args(args).exec();
    Err(format!("{}: {}", program, e))
}

/// The fingerprint of the seed on /usr now, if it records one.
pub fn mounted() -> Option<String> {
    let fp = fs::read_to_string("/usr/share/asta/seed-fingerprint").ok()?.trim().to_string();
    valid(&fp).then_some(fp)
}

/// Remove unpacked seeds except those in `keep` and the one on /usr.
pub fn gc(keep: &[String]) {
    let current = mounted();
    let Ok(entries) = fs::read_dir(SEEDS) else { return };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if keep.contains(&name) || current.as_deref() == Some(name.as_str()) {
            continue;
        }
        if (valid(&name) || name.starts_with(".tmp-")) && fs::remove_dir_all(e.path()).is_ok() {
            println!("removed seed {} (no boot image needs it now)", name.get(..16).unwrap_or(&name));
        }
    }
}

/// For `asta upgrade --status`: where /usr comes from.
pub fn describe() -> String {
    match mounted() {
        Some(fp) if ready(&fp) => format!("{}, unpacked on /persist/seeds", fp.get(..16).unwrap_or(&fp)),
        Some(fp) => format!("{}, on the seed partition", fp.get(..16).unwrap_or(&fp)),
        None => "on the seed partition".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::parse;
    const FP: &str = "0c12fb158a02cf0e0c12fb158a02cf0e0c12fb158a02cf0e0c12fb158a02cf0e";
    fn sum() -> String {
        "a".repeat(64)
    }

    #[test]
    fn a_good_manifest_parses() {
        let text = format!("asta-seed-manifest 1\nfingerprint {}\nbuilt 2026-12-05T00:00:00Z\npackages bash gcc rust \npart asta-seed.tar.zst.part00 {} 100\npart asta-seed.tar.zst.part01 {} 50\n", FP, sum(), sum());
        let parts = parse(&text, FP).unwrap_or_default();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts.iter().map(|p| p.size).sum::<u64>(), 150);
    }

    #[test]
    fn another_fingerprint_or_odd_lines_are_refused() {
        let other = FP.replace('0', "1");
        assert!(parse(&format!("asta-seed-manifest 1\nfingerprint {}\npart asta-seed.tar.zst.part00 {} 1\n", other, sum()), FP).is_err());
        assert!(parse(&format!("asta-seed-manifest 1\nfingerprint {}\npart asta-seed.tar.zst.part00 {} 1\n", &FP[..16], sum()), FP).is_err());
        assert!(parse(&format!("asta-seed-manifest 1\nfingerprint {}\npart ../evil {} 1\n", FP, sum()), FP).is_err());
        assert!(parse(&format!("asta-seed-manifest 1\nfingerprint {}\npart asta-seed.tar.zst.part01 {} 1\n", FP, sum()), FP).is_err());
        assert!(parse(&format!("asta-seed-manifest 1\nfingerprint {}\n", FP), FP).is_err());
        assert!(parse(&format!("asta-seed-manifest 1\nfingerprint {}\npart asta-seed.tar.zst.part00 {} 1\nextra\n", FP, sum()), FP).is_err());
    }
}
