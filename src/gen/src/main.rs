//! gen: Asta's generations.
//!
//!   gen build [-m MESSAGE]       commit /src, build what system.spec lists, make a generation
//!   gen switch [N] [--probation SECS]   make generation N (default: newest) current, on probation
//!   gen check                    the checks a generation must pass (services, network, spec checks)
//!   gen confirm [N]              keep the generation on probation (runs gen check first)
//!   gen reject [N] [REASON]      roll it back now
//!   gen rollback [N] [--only COMPONENT]   a new generation from release N's builds
//!   gen log | gen status | gen gc
//!
//! Layout (on the root partition, /persist):
//!   src/                 the whole OS as source, in git; src/system.spec says what's on
//!   store/<hash>-<name>/ built programs, by content hash, read-only
//!   generations/N/       manifest, spec, message, commit, status, bin/ (links into the store)
//!   current -> generations/N    what runs now (/current)
//!   release -> generations/M    the last confirmed generation
//!
//! A generation on probation is kept only if its checks pass and (when Claude
//! is logged in) a headless Claude Code run confirms it. Silence, a failed
//! check or a rejection rolls it back automatically.

#![forbid(unsafe_code)]

use asta_sys::spec::Spec;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

const ROOT: &str = "/persist";
const SRC: &str = "/persist/src";
const STORE: &str = "/persist/store";
const GENS: &str = "/persist/generations";
const CURRENT: &str = "/persist/current";
const RELEASE: &str = "/persist/release";
const TARGET: &str = "/persist/build/target";
const TRIPLE: &str = "x86_64-unknown-linux-musl";
const TOKENS: &str = "/run/asta/gen-confirm";
const DEFAULT_PROBATION: u64 = 120;
/// Claude Code, when the person chose it as their coding agent (it reviews
/// generations on probation; without it, the checks alone decide).
const CLAUDE: &str = "/persist/agents/bin/claude";
/// AstaBoot's list of generations, on the EFI system partition.
const BOOT_LIST: &str = "/boot/EFI/asta/generations.txt";

type R<T> = Result<T, String>;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match dispatch(&args.iter().map(String::as_str).collect::<Vec<_>>()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("gen: {}", e);
            ExitCode::FAILURE
        }
    }
}

fn dispatch(a: &[&str]) -> R<()> {
    match a {
        ["build"] => build(""),
        ["build", "-m", msg] => build(msg),
        ["build", "--package", "-m", msg] => build_as(msg, true),
        // The boot image too (kernel, init, the trusted core, boot/rootfs),
        // staged for the next restart, on probation (asta upgrade --local).
        ["build", "--boot"] => boot_build(None),
        ["build", "--boot", "-m", msg] => boot_build(Some(msg)),
        ["switch"] => switch(None, DEFAULT_PROBATION),
        ["switch", "--probation", s] => switch(None, secs(s)?),
        ["switch", n] => switch(Some(num(n)?), DEFAULT_PROBATION),
        ["switch", n, "--probation", s] => switch(Some(num(n)?), secs(s)?),
        ["check"] => check().map(|()| println!("gen check: all passed")),
        ["confirm"] => confirm(None),
        ["confirm", n] => confirm(Some(num(n)?)),
        ["reject"] => reject(None, "rejected"),
        ["reject", n] => reject(Some(num(n)?), "rejected"),
        ["reject", n, reason] => reject(Some(num(n)?), reason),
        ["rollback"] => rollback(None, None),
        ["rollback", n] => rollback(Some(num(n)?), None),
        ["rollback", n, "--only", c] => rollback(Some(num(n)?), Some(c)),
        ["log"] => log(),
        ["status"] => status(),
        ["gc"] => gc(),
        ["probation", n, s] => probation(num(n)?, secs(s)?),
        ["recover"] => recover(),
        ["boot", n] => boot(num(n)?),
        ["boot-list"] => {
            boot_list();
            Ok(())
        }
        _ => Err("usage: gen build [--boot] [-m MSG] | switch [N] [--probation SECS] | check | confirm [N] | reject [N] [REASON] | rollback [N] [--only COMPONENT] | log | status | gc".into()),
    }
}

fn boot_build(message: Option<&str>) -> R<()> {
    need_root("gen build --boot")?;
    let mut cmd = Command::new("/asta/asta");
    cmd.args(["upgrade", "--local"]);
    if let Some(m) = message {
        cmd.args(["-m", m]);
    }
    let st = cmd.status().map_err(|e| format!("asta: {}", e))?;
    if st.success() {
        Ok(())
    } else {
        Err("the boot image wasn't staged (see above)".into())
    }
}

fn num(s: &str) -> R<u32> {
    s.parse().map_err(|_bad| format!("{:?} isn't a generation number", s))
}

fn secs(s: &str) -> R<u64> {
    s.parse().ok().filter(|v| (10..=3600).contains(v)).ok_or_else(|| "probation must be 10 to 3600 seconds".to_string())
}

fn is_root() -> bool {
    use std::os::unix::fs::MetadataExt;
    fs::metadata("/proc/self").map(|m| m.uid() == 0).unwrap_or(false)
}

fn need_root(what: &str) -> R<()> {
    if is_root() {
        return Ok(());
    }
    Err(format!("{} needs root. In user mode, use the root shell from the console menu, or set claude-root yes", what))
}

// ------------------------------------------------------------------ generations on disk

fn gen_dir(n: u32) -> String {
    format!("{}/{}", GENS, n)
}

/// A small text file, trimmed; at most 64 KB is read (a token file another
/// user can write must not be able to exhaust the watcher's memory).
fn read(path: &str) -> String {
    use std::io::Read;
    let mut s = String::new();
    if let Ok(f) = fs::File::open(path) {
        let _ = f.take(64 * 1024).read_to_string(&mut s);
    }
    s.trim().to_string()
}

fn write(path: &str, text: &str) -> R<()> {
    let tmp = format!("{}.new", path);
    fs::write(&tmp, format!("{}\n", text)).map_err(|e| format!("{}: {}", tmp, e))?;
    fs::rename(&tmp, path).map_err(|e| format!("{}: {}", path, e))
}

fn status_of(n: u32) -> String {
    read(&format!("{}/status", gen_dir(n)))
}

fn set_status(n: u32, s: &str) -> R<()> {
    write(&format!("{}/status", gen_dir(n)), s)?;
    boot_list();
    Ok(())
}

/// Tell AstaBoot which generations can be booted (the confirmed ones) and
/// which is current. Best effort: a machine without the EFI partition
/// mounted (the live CD) has no list.
fn boot_list() {
    if fs::metadata("/boot/EFI/asta").is_err() {
        return;
    }
    let mut text = String::new();
    if let Some(c) = current() {
        text.push_str(&format!("current\t{}\n", c));
    }
    for n in generations() {
        if status_of(n) == "confirmed" {
            let msg: String = read(&format!("{}/message", gen_dir(n))).chars().map(|c| if c.is_control() { ' ' } else { c }).take(100).collect();
            text.push_str(&format!("{}\tconfirmed\t{}\n", n, msg));
        }
    }
    let tmp = format!("{}.new", BOOT_LIST);
    if fs::write(&tmp, text).and_then(|()| fs::rename(&tmp, BOOT_LIST)).is_err() {
        eprintln!("gen: couldn't update {}", BOOT_LIST);
    }
    asta_sys::sync();
}

/// Boot-time choice (AstaBoot passed asta.gen=N): make confirmed
/// generation N current and the release. Run by init before anything starts.
fn boot(n: u32) -> R<()> {
    need_root("gen boot")?;
    if current() == Some(n) {
        return Ok(());
    }
    if status_of(n) != "confirmed" {
        return Err(format!("generation {} can't be booted ({})", n, status_of(n)));
    }
    point(CURRENT, n)?;
    point(RELEASE, n)?;
    let _ = fs::OpenOptions::new().create(true).append(true).open(format!("{}/boots", gen_dir(n))).and_then(|mut f| {
        use std::io::Write;
        writeln!(f, "chosen at boot")
    });
    println!("gen: booted generation {} (chosen at boot); /src is unchanged: gen rollback {} brings its source back too", n, n);
    Ok(())
}

fn generations() -> Vec<u32> {
    let mut v: Vec<u32> = fs::read_dir(GENS).map(|d| d.flatten().filter_map(|e| e.file_name().to_str().and_then(|n| n.parse().ok())).collect()).unwrap_or_default();
    v.sort_unstable();
    v
}

fn link_target(link: &str) -> Option<u32> {
    fs::read_link(link).ok()?.file_name()?.to_str()?.parse().ok()
}

fn current() -> Option<u32> {
    link_target(CURRENT)
}

fn release() -> Option<u32> {
    link_target(RELEASE)
}

/// Point `link` at generation n: a new symlink renamed over the old one,
/// with the directory synced before and after.
fn point(link: &str, n: u32) -> R<()> {
    let tmp = format!("{}.new", link);
    let _ = fs::remove_file(&tmp);
    symlink(format!("generations/{}", n), &tmp).map_err(|e| format!("{}: {}", tmp, e))?;
    asta_sys::sync();
    fs::rename(&tmp, link).map_err(|e| format!("{}: {}", link, e))?;
    asta_sys::sync();
    boot_list();
    Ok(())
}

/// binary name -> store path
fn manifest(n: u32) -> BTreeMap<String, String> {
    read(&format!("{}/manifest", gen_dir(n)))
        .lines()
        .filter_map(|l| l.split_once(' ').map(|(a, b)| (a.to_string(), b.to_string())))
        .collect()
}

fn spec_of(n: u32) -> R<Spec> {
    Spec::parse(&fs::read_to_string(format!("{}/spec", gen_dir(n))).map_err(|e| format!("generation {}: {}", n, e))?)
}

fn run(program: &str, args: &[&str], dir: &str) -> R<String> {
    let out = Command::new(program).args(args).current_dir(dir).stdin(Stdio::null()).output().map_err(|e| format!("{}: {}", program, e))?;
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    if out.status.success() {
        Ok(text)
    } else {
        Err(format!("{} {} failed:\n{}", program, args.join(" "), text.trim()))
    }
}

fn git(args: &[&str]) -> R<String> {
    // Never run repository hooks or an fsmonitor as root, whatever /src's
    // config says; trust exactly /persist/src.
    let mut all = vec![
        "-c", "user.name=asta", "-c", "user.email=asta@localhost", "-c", "safe.directory=/persist/src",
        "-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=false",
    ];
    all.extend_from_slice(args);
    run("/usr/bin/git", &all, SRC)
}

/// Make generation `n` from a manifest and spec text.
fn make_generation(n: u32, files: &BTreeMap<String, String>, spec_text: &str, message: &str, commit: &str) -> R<()> {
    let dir = gen_dir(n);
    fs::create_dir_all(format!("{}/bin", dir)).map_err(|e| format!("{}: {}", dir, e))?;
    fs::create_dir_all(format!("{}/pkg", dir)).map_err(|e| format!("{}: {}", dir, e))?;
    let unprivileged = Spec::parse(spec_text).map(|s| s.unprivileged).unwrap_or_default();
    let mut m = String::new();
    for (bin, store) in files {
        m.push_str(&format!("{} {}\n", bin, store));
        let _ = fs::remove_file(format!("{}/bin/{}", dir, bin));
        let _ = fs::remove_file(format!("{}/pkg/{}", dir, bin));
        if unprivileged.contains(bin) {
            // A prompt package: /current/bin/BIN is asta-pkg, which drops to
            // an unprivileged user before running /current/pkg/BIN.
            symlink(format!("{}/bin/{}", store, bin), format!("{}/pkg/{}", dir, bin)).map_err(|e| e.to_string())?;
            symlink("/asta/asta-pkg", format!("{}/bin/{}", dir, bin)).map_err(|e| e.to_string())?;
        } else {
            symlink(format!("{}/bin/{}", store, bin), format!("{}/bin/{}", dir, bin)).map_err(|e| e.to_string())?;
        }
    }
    write(&format!("{}/manifest", dir), m.trim_end())?;
    write(&format!("{}/spec", dir), spec_text.trim_end())?;
    write(&format!("{}/message", dir), message)?;
    write(&format!("{}/commit", dir), commit)?;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    write(&format!("{}/created", dir), &now.to_string())?;
    set_status(n, "built")
}

// ------------------------------------------------------------------ build

fn build(message: &str) -> R<()> {
    build_as(message, false)
}

/// Prompt packages are compiled by pkgcc (uid 1004), which can't read
/// anything secret, so nothing in their code can act as root at build time.
const PKGCC_UID: u32 = 1004;
const PKG_TARGET: &str = "/persist/build/pkg-target";
/// Prompt packages live in their own workspace, which root's excludes, so
/// no cargo command root runs in /src ever compiles them.
const PKG_WORKSPACE: &str = "/persist/src/pkgs";
/// The workspace crates packages may depend on.
const PKG_DEPS: &[&str] = &["gui", "wayland-wire", "asta-sys", "agent-core"];
const PKGAPP_GID: u32 = 1002;

/// Kill every process of `uid` (what an unprivileged build left running).
/// Fails if any survive.
fn kill_uid(uid: u32) -> R<()> {
    use std::os::unix::fs::MetadataExt;
    for _ in 0..100 {
        let mut found = false;
        for entry in fs::read_dir("/proc").into_iter().flatten().flatten() {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else { continue };
            if entry.metadata().map(|m| m.uid() == uid).unwrap_or(false) {
                found = true;
                let _ = asta_sys::kill(pid, 9);
            }
        }
        if !found {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(format!("processes of uid {} keep running", uid))
}

/// Build prompt packages' crates as pkgcc, in pkgcc's own target directory.
fn build_packages(pkgs: &[&str]) -> R<()> {
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::process::CommandExt;
    match fs::symlink_metadata(PKG_TARGET) {
        Ok(m) if m.is_dir() && m.uid() == PKGCC_UID => {}
        Ok(_) => return Err(format!("{} isn't pkgcc's directory", PKG_TARGET)),
        Err(_) => {
            fs::create_dir_all("/persist/build").map_err(|e| e.to_string())?;
            fs::create_dir(PKG_TARGET).map_err(|e| e.to_string())?;
            std::os::unix::fs::chown(PKG_TARGET, Some(PKGCC_UID), Some(PKGCC_UID)).map_err(|e| e.to_string())?;
            fs::set_permissions(PKG_TARGET, fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
        }
    }
    let mut args = vec!["build", "--release", "--offline", "--locked", "--quiet", "--target", TRIPLE];
    for p in pkgs {
        args.push("-p");
        args.push(p);
    }
    let home = format!("{}/home", PKG_TARGET);
    let status = Command::new("/usr/bin/cargo")
        .args(&args)
        .current_dir(PKG_WORKSPACE)
        .env_clear()
        .env("PATH", "/usr/bin")
        .env("HOME", &home)
        .env("CARGO_HOME", &home)
        .env("CARGO_TARGET_DIR", PKG_TARGET)
        .uid(PKGCC_UID)
        .gid(PKGCC_UID)
        .stdin(Stdio::null())
        .status()
        .map_err(|e| format!("cargo: {}", e))?;
    kill_uid(PKGCC_UID)?;
    if !status.success() {
        return Err("the package build failed; nothing changed".into());
    }
    Ok(())
}

/// A package's store entry: only root (which asta-pkg turns into pkgapp)
/// and pkgapp may run it.
fn restrict_package(store: &str, bin: &str) -> R<()> {
    let (dir, file) = (format!("{}/bin", store), format!("{}/bin/{}", store, bin));
    for (p, mode) in [(&file, 0o550), (&dir, 0o750)] {
        if fs::symlink_metadata(p).map(|m| m.file_type().is_symlink()).unwrap_or(true) {
            return Err(format!("{} isn't a store entry", p));
        }
        std::os::unix::fs::chown(p, Some(0), Some(PKGAPP_GID)).map_err(|e| e.to_string())?;
        fs::set_permissions(p, fs::Permissions::from_mode(mode)).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn build_as(message: &str, package: bool) -> R<()> {
    need_root("gen build")?;
    if let Some(p) = on_probation() {
        return Err(format!("generation {} is on probation; wait for it to be confirmed or rolled back first", p));
    }
    let spec_text = fs::read_to_string(format!("{}/system.spec", SRC)).map_err(|e| format!("{}/system.spec: {}", SRC, e))?;
    let spec = Spec::parse(&spec_text)?;
    // Bring Cargo.lock up to date without compiling anything (cargo metadata
    // runs no build scripts), so unprivileged builds can use --locked.
    let meta = Command::new("/usr/bin/cargo").args(["metadata", "--offline", "--format-version", "1"]).current_dir(SRC).env("CARGO_TARGET_DIR", TARGET).env("PATH", "/usr/bin").stdout(Stdio::null()).status().map_err(|e| format!("cargo: {}", e))?;
    if !meta.success() {
        return Err("cargo can't read the workspace (see above)".into());
    }
    if !spec.unprivileged.is_empty() && fs::metadata(format!("{}/Cargo.toml", PKG_WORKSPACE)).is_ok() {
        let meta = Command::new("/usr/bin/cargo").args(["metadata", "--offline", "--format-version", "1"]).current_dir(PKG_WORKSPACE).env("CARGO_TARGET_DIR", TARGET).env("PATH", "/usr/bin").stdout(Stdio::null()).status().map_err(|e| format!("cargo: {}", e))?;
        if !meta.success() {
            return Err("cargo can't read the packages' workspace (see above)".into());
        }
    }
    // Every change is a commit carrying the request that caused it.
    git(&["add", "-A"])?;
    let dirty = !git(&["status", "--porcelain"])?.trim().is_empty();
    if dirty {
        let msg = if message.is_empty() { "change (no message given)" } else { message };
        git(&["commit", "-q", "-m", msg])?;
    }
    let commit = git(&["rev-parse", "--short", "HEAD"])?.trim().to_string();
    // Only what changed since the current generation is rebuilt; the rest
    // keeps its store path (like a cache keyed by source).
    let base = current().map(|c| read(&format!("{}/commit", gen_dir(c)))).unwrap_or_default();
    let old = current().map(manifest).unwrap_or_default();
    let changed: Vec<String> = if base.is_empty() {
        Vec::new()
    } else {
        git(&["diff", "--name-only", &base, "HEAD"])?.lines().map(str::to_string).collect()
    };
    // A different seed (a new compiler and libraries, after an upgrade)
    // rebuilds everything, as a change to the workspace does.
    let seed = seed_now();
    let other_seed = current().is_some_and(|c| read(&format!("{}/seed", gen_dir(c))) != seed);
    let everything = base.is_empty() || other_seed || changed.iter().any(|f| f == "Cargo.toml" || f == "Cargo.lock" || f == "pkgs/Cargo.toml" || f == "pkgs/Cargo.lock");
    let packages = workspace_packages();
    let mut rebuild = Vec::new();
    for (name, (pkg, bin)) in &spec.components {
        let dirs = if spec.unprivileged.contains(bin) {
            let mut d = vec![format!("pkgs/{}", pkg)];
            d.extend(PKG_DEPS.iter().map(|x| (*x).to_string()));
            d
        } else {
            package_dirs(pkg, &packages)
        };
        let touched = changed.iter().any(|f| dirs.iter().any(|d| f.starts_with(&format!("{}/", d))));
        let have = old.get(bin).is_some_and(|s| Path::new(s).exists());
        if everything || touched || !have {
            rebuild.push(name.clone());
        }
    }
    let is_pkg = |name: &str| spec.components.get(name).is_some_and(|(_, bin)| spec.unprivileged.contains(bin));
    let pkg_rebuild: Vec<&str> = rebuild.iter().filter(|n| is_pkg(n)).filter_map(|n| spec.components.get(n.as_str()).map(|(p, _)| p.as_str())).collect();
    if !pkg_rebuild.is_empty() {
        println!("== building prompt packages as pkgcc: {}", pkg_rebuild.join(", "));
        build_packages(&pkg_rebuild)?;
    }
    let root_rebuild: Vec<String> = rebuild.iter().filter(|n| !is_pkg(n)).cloned().collect();
    if !root_rebuild.is_empty() {
        // The target is named, so the output path never depends on config.
        let mut args = vec!["build", "--release", "--offline", "--quiet", "--target", TRIPLE];
        for name in &root_rebuild {
            if let Some((pkg, _)) = spec.components.get(name) {
                args.push("-p");
                args.push(pkg);
            }
        }
        println!("== building {}", root_rebuild.join(", "));
        let out = Command::new("/usr/bin/cargo").args(&args).current_dir(SRC).env("CARGO_TARGET_DIR", TARGET).env("PATH", "/usr/bin").status().map_err(|e| format!("cargo: {}", e))?;
        if !out.success() {
            return Err("the build failed; nothing changed (fix it and run gen build again)".into());
        }
    } else {
        println!("== nothing to rebuild");
    }
    // Into the store, by content hash.
    let mut files = BTreeMap::new();
    for (name, (_pkg, bin)) in &spec.components {
        if !rebuild.contains(name) {
            if let Some(store) = old.get(bin) {
                if spec.unprivileged.contains(bin) {
                    restrict_package(store, bin)?;
                }
                files.insert(bin.clone(), store.clone());
                continue;
            }
        }
        let built = if spec.unprivileged.contains(bin) {
            // pkgcc's output: a plain file (pkgcc is gone, so it can't change now).
            let dir = format!("{}/{}", PKG_TARGET, TRIPLE);
            let rel = format!("{}/release", dir);
            let p = format!("{}/{}", rel, bin);
            let plain = |path: &str, file: bool| fs::symlink_metadata(path).map(|m| if file { m.is_file() } else { m.is_dir() }).unwrap_or(false);
            if !plain(&dir, false) || !plain(&rel, false) || !plain(&p, true) {
                return Err(format!("{} isn't a built program", p));
            }
            p
        } else {
            format!("{}/{}/release/{}", TARGET, TRIPLE, bin)
        };
        let sum = run("/usr/bin/sha256sum", &[&built], "/")?;
        let hash: String = sum.chars().take(16).collect();
        if hash.len() != 16 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("couldn't hash {}", built));
        }
        let store = format!("{}/{}-{}", STORE, hash, name);
        if fs::metadata(&store).is_err() {
            let tmp = format!("{}.tmp", store);
            let _ = fs::remove_dir_all(&tmp);
            fs::create_dir_all(format!("{}/bin", tmp)).map_err(|e| e.to_string())?;
            fs::copy(&built, format!("{}/bin/{}", tmp, bin)).map_err(|e| format!("{}: {}", built, e))?;
            if spec.unprivileged.contains(bin) {
                restrict_package(&tmp, bin)?;
            } else {
                fs::set_permissions(format!("{}/bin/{}", tmp, bin), fs::Permissions::from_mode(0o555)).map_err(|e| e.to_string())?;
                fs::set_permissions(format!("{}/bin", tmp), fs::Permissions::from_mode(0o555)).map_err(|e| e.to_string())?;
            }
            fs::rename(&tmp, &store).map_err(|e| e.to_string())?;
        } else if spec.unprivileged.contains(bin) {
            restrict_package(&store, bin)?;
        }
        files.insert(bin.clone(), store);
    }
    let n = generations().last().copied().unwrap_or(0).saturating_add(1);
    let msg = if message.is_empty() { git(&["log", "-1", "--format=%s"])?.trim().to_string() } else { message.to_string() };
    make_generation(n, &files, &spec_text, &msg, &commit)?;
    if !seed.is_empty() {
        write(&format!("{}/seed", gen_dir(n)), &seed)?;
    }
    if package || rebuild.iter().any(|n| is_pkg(n)) {
        // A package (new, or rebuilt because a crate it uses changed):
        // probation won't run it for, or show it to, a Claude that may be root.
        write(&format!("{}/package", gen_dir(n)), "1")?;
    }
    println!("== generation {} built (commit {}). Next: gen switch", n, commit);
    Ok(())
}

/// The fingerprint of the seed on /usr (the compilers this build uses), if it records one.
fn seed_now() -> String {
    let fp = read("/usr/share/asta/seed-fingerprint");
    if fp.len() == 64 && fp.bytes().all(|b| b.is_ascii_hexdigit()) {
        fp
    } else {
        String::new()
    }
}

/// Workspace packages: name -> (directory, path dependencies' directories).
fn workspace_packages() -> BTreeMap<String, (String, Vec<String>)> {
    let mut out = BTreeMap::new();
    let root = fs::read_to_string(format!("{}/Cargo.toml", SRC)).unwrap_or_default();
    let members: Vec<String> = root
        .split("members")
        .nth(1)
        .and_then(|r| r.split('[').nth(1))
        .and_then(|r| r.split(']').next())
        .map(|list| list.split(',').map(|m| m.trim().trim_matches('"').to_string()).filter(|m| !m.is_empty()).collect())
        .unwrap_or_default();
    for dir in members {
        let toml = fs::read_to_string(format!("{}/{}/Cargo.toml", SRC, dir)).unwrap_or_default();
        let name = toml.lines().find_map(|l| l.trim().strip_prefix("name = ").map(|v| v.trim_matches('"').to_string()));
        let deps: Vec<String> = toml
            .lines()
            .filter_map(|l| l.split("path = \"").nth(1).and_then(|p| p.split('"').next()))
            .map(|p| normalize(&format!("{}/{}", dir, p)))
            .collect();
        if let Some(n) = name {
            out.insert(n, (dir, deps));
        }
    }
    out
}

/// "apps/term/../../gui" -> "gui"
fn normalize(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for p in path.split('/') {
        match p {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            p => parts.push(p),
        }
    }
    parts.join("/")
}

/// A package's directory and every path dependency's, transitively.
fn package_dirs(pkg: &str, packages: &BTreeMap<String, (String, Vec<String>)>) -> Vec<String> {
    let mut dirs: Vec<String> = Vec::new();
    let mut todo: Vec<String> = packages.get(pkg).map(|(d, _)| vec![d.clone()]).unwrap_or_default();
    while let Some(d) = todo.pop() {
        if dirs.contains(&d) || dirs.len() > 100 {
            continue;
        }
        if let Some((_, deps)) = packages.values().find(|(dir, _)| *dir == d) {
            todo.extend(deps.iter().cloned());
        }
        dirs.push(d);
    }
    dirs
}

// ------------------------------------------------------------------ switch, probation, confirm

/// What a generation changes, in terms of power rather than code.
fn diff(from: Option<u32>, to: u32) -> R<String> {
    let new = spec_of(to)?;
    let old = from.map(spec_of).transpose()?.unwrap_or_default();
    let (om, nm) = (from.map(manifest).unwrap_or_default(), manifest(to));
    let mut d = String::new();
    for (bin, store) in &nm {
        match om.get(bin) {
            None => d.push_str(&format!("  + new program {}\n", bin)),
            Some(s) if s != store => d.push_str(&format!("  ~ {} rebuilt\n", bin)),
            _ => {}
        }
    }
    for bin in om.keys().filter(|b| !nm.contains_key(*b)) {
        d.push_str(&format!("  - program {} removed\n", bin));
    }
    for (name, svc) in &new.services {
        match old.services.get(name) {
            None => d.push_str(&format!("  + new service {} (runs {})\n", name, svc.exec.join(" "))),
            Some(o) if o != svc => d.push_str(&format!("  ~ service {} changed\n", name)),
            _ => {}
        }
    }
    for name in old.services.keys().filter(|s| !new.services.contains_key(*s)) {
        d.push_str(&format!("  - service {} removed\n", name));
    }
    if d.is_empty() {
        d.push_str("  no new programs or services\n");
    }
    Ok(format!("generation {} wants to:\n{}", to, d))
}

/// After /current moves: restart what changed (services, and the GUI if its
/// program changed).
fn restart_affected(from: Option<u32>, to: u32) {
    let _ = Command::new("/asta/svc").arg("reload").stdout(Stdio::null()).status();
    let changed = |bin: &str| from.map(manifest).unwrap_or_default().get(bin) != manifest(to).get(bin);
    if changed("asta-compositor") && read("/run/asta/gui.status").starts_with("on") {
        // Restarting the GUI closes its windows: from a terminal inside it,
        // that would end this very session (an agent's, say). Leave it then.
        if inside_gui_terminal() {
            println!("The new compositor takes effect when the GUI restarts, which closes its windows (this one too):");
            println!("  asta gui stop; asta gui start   (best from a text console, Ctrl+Alt+F1)");
            return;
        }
        let _ = Command::new("/asta/asta").args(["gui", "stop"]).status();
        std::thread::sleep(Duration::from_secs(1));
        let _ = Command::new("/asta/asta").args(["gui", "start"]).status();
    }
}

/// Whether this process runs (somewhere below) a terminal window of the GUI.
fn inside_gui_terminal() -> bool {
    let mut pid = std::process::id();
    for _ in 0..64 {
        let Ok(stat) = fs::read_to_string(format!("/proc/{}/stat", pid)) else { return false };
        // "PID (comm) STATE PPID ...": comm may hold spaces or ')', so split at the last ')'.
        let Some((head, rest)) = stat.rsplit_once(')') else { return false };
        if head.split_once('(').is_some_and(|(_, comm)| comm == "asta-term") {
            return true;
        }
        match rest.split_whitespace().nth(1).and_then(|p| p.parse::<u32>().ok()) {
            Some(parent) if parent > 1 => pid = parent,
            _ => return false,
        }
    }
    false
}

/// What every switch needs: nothing on probation, and room on /persist.
fn can_switch() -> R<()> {
    if let Some(p) = generations().into_iter().find(|g| status_of(*g) == "probation") {
        return Err(format!("generation {} is still on probation; wait for it, or gen reject {}", p, p));
    }
    let free = run("/usr/bin/df", &["-Pk", ROOT], "/")?;
    let avail_kb: u64 = free.lines().nth(1).and_then(|l| l.split_whitespace().nth(3)).and_then(|v| v.parse().ok()).unwrap_or(0);
    if avail_kb < 200 * 1024 {
        return Err("less than 200 MB free on /persist; run gen gc first".into());
    }
    Ok(())
}

/// A commit's full hash (generations record short ones, which git may
/// lengthen as the repository grows).
fn full_hash(rev: &str) -> String {
    if rev.is_empty() {
        return String::new();
    }
    git(&["rev-parse", "--verify", "--quiet", &format!("{}^{{commit}}", rev)]).map(|s| s.trim().to_string()).unwrap_or_default()
}

fn switch(n: Option<u32>, probation_secs: u64) -> R<()> {
    need_root("gen switch")?;
    let n = match n {
        Some(n) => n,
        None => generations().into_iter().rev().find(|g| status_of(*g) == "built").ok_or("no built generation to switch to (gen build first)")?,
    };
    if !Path::new(&gen_dir(n)).exists() {
        return Err(format!("no generation {}", n));
    }
    can_switch()?;
    let from = current();
    let d = diff(from, n)?;
    print!("{}", d);
    write(&format!("{}/diff", gen_dir(n)), d.trim_end())?;
    if release().is_none() {
        if let Some(f) = from {
            point(RELEASE, f)?;
        }
    }
    set_status(n, "probation")?;
    point(CURRENT, n)?;
    restart_affected(from, n);
    // The watcher runs on its own: it checks, asks Claude to review, and
    // rolls back unless the generation is confirmed in time.
    let log = fs::File::create(format!("{}/log", gen_dir(n))).map_err(|e| e.to_string())?;
    let err = log.try_clone().map_err(|e| e.to_string())?;
    Command::new("/proc/self/exe")
        .args(["probation", &n.to_string(), &probation_secs.to_string()])
        .stdin(Stdio::null())
        .stdout(log)
        .stderr(err)
        .spawn()
        .map_err(|e| format!("can't start the probation watcher: {}", e))?;
    println!("generation {} is live on probation ({} s). It's kept only if its checks pass{}.", n, probation_secs, if claude_available() { " and Claude confirms it" } else { "" });
    Ok(())
}

/// Built-in and spec checks. Errors name the first failure.
fn check() -> R<()> {
    let n = current().ok_or("no current generation")?;
    let spec = spec_of(n)?;
    // Every service the spec declares is running and healthy.
    if !spec.services.is_empty() {
        let status = run("/asta/svc", &["status"], "/").unwrap_or_else(|e| e);
        for (name, svc) in &spec.services {
            let line = status.lines().find(|l| l.split_whitespace().next() == Some(name.as_str())).unwrap_or("");
            if !line.contains(" running") {
                return Err(format!("service {} isn't running ({})", name, line.trim()));
            }
            if let Some((prog, args)) = svc.health.split_first() {
                run(prog, &args.iter().map(String::as_str).collect::<Vec<_>>(), "/").map_err(|e| format!("service {} is unhealthy: {}", name, e))?;
            }
        }
    }
    // The network, if one is configured, still works.
    let routes = fs::read_to_string("/proc/net/route").unwrap_or_default();
    let net_configured = fs::read_to_string("/run/asta/network.conf").map(|c| c.contains("ip address")).unwrap_or(false);
    if net_configured && routes.lines().count() < 2 {
        return Err("the network is down (no routes)".into());
    }
    // And whatever the spec asks.
    for c in &spec.checks {
        if let Some((prog, args)) = c.split_first() {
            run(prog, &args.iter().map(String::as_str).collect::<Vec<_>>(), "/").map_err(|e| format!("check failed: {}", e))?;
        }
    }
    Ok(())
}

/// Restart counts per service, from svc's status.
fn restarts() -> BTreeMap<String, u64> {
    read("/run/asta/svc.status")
        .lines()
        .filter_map(|l| {
            let name = l.split_whitespace().next()?.to_string();
            let n = l.split("restarts ").nth(1)?.split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()?;
            Some((name, n))
        })
        .collect()
}

fn claude_available() -> bool {
    let (s, _) = asta_sys::settings::Settings::load();
    let home = if s.claude_root.unwrap_or(false) { "/root" } else { "/home/claude" };
    fs::metadata(CLAUDE).is_ok() && fs::metadata(format!("{}/.claude/.credentials.json", home)).is_ok()
}

/// The watcher for generation n: check, ask Claude, decide.
fn probation(n: u32, secs: u64) -> R<()> {
    need_root("gen probation")?;
    // A session of its own, with no controlling terminal: nothing it starts
    // (above all the reviewer, which may run as the claude user) can reach
    // the terminal of whoever ran gen switch.
    asta_sys::setsid().map_err(|e| format!("setsid: {}", e))?;
    let start = Instant::now();
    let limit = Duration::from_secs(secs);
    println!("probation for generation {}: {} s", n, secs);
    fs::create_dir_all(TOKENS).map_err(|e| e.to_string())?;
    let token = format!("{}/{}", TOKENS, n);
    let _ = fs::remove_file(&token);
    // Give restarted services a moment to come up.
    std::thread::sleep(Duration::from_secs(5).min(limit.checked_div(4).unwrap_or_default()));
    if let Err(e) = check() {
        return roll_back(n, &format!("gen check failed: {}", e));
    }
    println!("gen check passed");
    // A service that crash-loops slowly can look fine at one moment: look
    // again after a pause, and fail if any service restarted in between.
    let before = restarts();
    std::thread::sleep(Duration::from_secs(10).min(limit.checked_div(4).unwrap_or_default()));
    if let Err(e) = check() {
        return roll_back(n, &format!("gen check failed: {}", e));
    }
    let after = restarts();
    if let Some(name) = after.iter().find(|(k, v)| before.get(*k).is_some_and(|b| *v > b)).map(|(k, _)| k) {
        return roll_back(n, &format!("service {} restarted during probation", name));
    }
    if status_of(n) != "probation" {
        return Ok(()); // decided by hand meanwhile (gen confirm / reject)
    }
    if fs::metadata(format!("{}/package", gen_dir(n))).is_ok() {
        println!("a prompt package (checked and reviewed by asta-pkg, never run as root): confirmed by the checks");
        return keep(n, "confirmed by gen check (prompt package)");
    }
    if !claude_available() {
        // No Claude to review (not logged in, or no network): a passing
        // check keeps the change; Claude can review it later.
        println!("Claude isn't available to review; confirmed by the checks");
        return keep(n, "confirmed by gen check (no Claude review)");
    }
    // Claude may confirm or reject through a token file it can write in
    // either mode, even when not root.
    fs::write(&token, "").map_err(|e| e.to_string())?;
    let (s, _) = asta_sys::settings::Settings::load();
    let as_root = s.claude_root.unwrap_or(false);
    if !as_root {
        use std::os::unix::fs::chown;
        chown(&token, Some(1000), Some(1000)).map_err(|e| e.to_string())?;
        fs::set_permissions(&token, fs::Permissions::from_mode(0o600)).map_err(|e| e.to_string())?;
    }
    let left = limit.saturating_sub(start.elapsed()).as_secs();
    let prompt = format!(
        "You are checking generation {n} of Asta, which is live on probation. It was made for this request: {msg}\n\n{diff}\n\n`gen check` already passed. Test that the change does what was asked (run the changed programs, read their output). If it works, run `gen confirm {n}`. If it doesn't, run `gen reject {n} \"what's wrong\"`. You have about {left} seconds; if you do neither, the change is rolled back.",
        msg = read(&format!("{}/message", gen_dir(n))),
        diff = read(&format!("{}/diff", gen_dir(n))),
    );
    let mut cmd = Command::new(CLAUDE);
    cmd.args(["-p", &prompt, "--allowedTools", "Bash", "Read", "Glob", "Grep"])
        .stdin(Stdio::null())
        .env_clear()
        .env("PATH", "/current/bin:/persist/agents/bin:/usr/bin:/asta")
        .env("TERM", "dumb")
        .env("LANG", "C.UTF-8");
    for var in ["HTTPS_PROXY", "HTTP_PROXY", "https_proxy", "http_proxy", "NO_PROXY", "no_proxy"] {
        if let Ok(v) = std::env::var(var) {
            cmd.env(var, v);
        }
    }
    if as_root {
        cmd.env("HOME", "/root").current_dir("/root");
    } else {
        use std::os::unix::process::CommandExt;
        cmd.env("HOME", "/home/claude").current_dir("/home/claude").uid(1000).gid(1000);
    }
    let mut child = cmd.spawn().map_err(|e| format!("claude: {}", e))?;
    loop {
        if status_of(n) != "probation" {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(()); // decided by hand meanwhile
        }
        let verdict = read(&token);
        if verdict == "confirm" {
            let _ = child.kill();
            let _ = child.wait();
            return match check() {
                Ok(()) => keep(n, "confirmed by Claude"),
                Err(e) => roll_back(n, &format!("confirmed, but gen check now fails: {}", e)),
            };
        }
        if let Some(reason) = verdict.strip_prefix("reject") {
            let _ = child.kill();
            let _ = child.wait();
            return roll_back(n, &format!("rejected by Claude:{}", reason));
        }
        if start.elapsed() >= limit {
            let _ = child.kill();
            let _ = child.wait();
            return roll_back(n, "no confirmation before the probation ended");
        }
        if let Ok(Some(_)) = child.try_wait() {
            // Claude finished without a verdict: it may have hit an API
            // problem. A passing check keeps the change (an outage never
            // rolls back a good change); otherwise roll back.
            if read(&token).is_empty() {
                return match check() {
                    Ok(()) => keep(n, "confirmed by gen check (Claude gave no verdict)"),
                    Err(e) => roll_back(n, &format!("gen check failed: {}", e)),
                };
            }
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// At boot (init runs this): a generation still on probation was never
/// confirmed, perhaps because it crashed the machine. Go back to the release.
fn recover() -> R<()> {
    need_root("gen recover")?;
    if let Some(n) = on_probation() {
        roll_back(n, "the machine restarted before it was confirmed")?;
    }
    // A link that's gone, or points at a generation that is: back to the
    // newest confirmed generation, so the machine still has its programs.
    let alive = |link: &str| link_target(link).is_some_and(|n| fs::metadata(gen_dir(n)).is_ok());
    if !alive(RELEASE) {
        let newest = generations().into_iter().rev().find(|g| status_of(*g) == "confirmed");
        let n = newest.ok_or("no confirmed generation to go back to")?;
        point(RELEASE, n)?;
        println!("{} was missing: it's generation {} again", RELEASE, n);
    }
    if !alive(CURRENT) {
        let n = release().ok_or("no release to go back to")?;
        point(CURRENT, n)?;
        println!("{} was missing: it's generation {} again", CURRENT, n);
    }
    Ok(())
}

/// The generation an upgrade (asta upgrade) is waiting on, if any.
const UPGRADE_PENDING: &str = "/persist/asta/upgrade/pending";

fn upgrade_generation() -> Option<u32> {
    read(UPGRADE_PENDING).lines().find_map(|l| l.strip_prefix("generation ")).and_then(|g| g.trim().parse().ok())
}

fn keep(n: u32, how: &str) -> R<()> {
    set_status(n, "confirmed")?;
    write(&format!("{}/verdict", gen_dir(n)), how)?;
    point(RELEASE, n)?;
    let _ = git(&["tag", "-f", &format!("gen-{}", n)]);
    let _ = fs::remove_file(format!("{}/{}", TOKENS, n));
    println!("generation {} confirmed: {}", n, how);
    // An upgrade's generation: its new boot image becomes the boot image.
    if upgrade_generation() == Some(n) {
        let _ = Command::new("/asta/asta").args(["upgrade", "--commit", &n.to_string()]).status();
    }
    // The person's own remote (asta remote set): push in the background.
    if git(&["remote", "get-url", "origin"]).is_ok() {
        let _ = Command::new("/asta/asta").args(["remote", "push", "--quiet"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
    }
    Ok(())
}

fn roll_back(n: u32, why: &str) -> R<()> {
    let to = release().filter(|r| *r != n);
    set_status(n, &format!("failed: {}", why))?;
    write(&format!("{}/verdict", gen_dir(n)), why)?;
    let _ = fs::remove_file(format!("{}/{}", TOKENS, n));
    // An upgrade's generation: asta upgrade puts /src, the vendor branch and
    // the boot image back, and restarts into the previous version.
    if upgrade_generation() == Some(n) {
        if let Some(r) = to {
            point(CURRENT, r)?;
        }
        println!("generation {} (an upgrade) rolled back: {}", n, why);
        let _ = Command::new("/asta/asta").args(["upgrade", "--abort", &n.to_string(), why]).status();
        return Ok(());
    }
    if let Some(r) = to {
        point(CURRENT, r)?;
        restart_affected(Some(n), r);
        // Keep the failed attempt's source on a branch, and put /src back,
        // but never over work that isn't part of that attempt.
        let commit = full_hash(&read(&format!("{}/commit", gen_dir(n))));
        let back = full_hash(&read(&format!("{}/commit", gen_dir(r))));
        let head = full_hash("HEAD");
        let clean = git(&["status", "--porcelain"]).map(|s| s.trim().is_empty()).unwrap_or(false);
        if !commit.is_empty() && !back.is_empty() && commit != back {
            let _ = git(&["branch", "-f", &format!("failed/gen-{}", n), "HEAD"]);
            if head == commit && clean {
                let _ = git(&["reset", "-q", "--hard", &back]);
            } else {
                println!("/src has changes beyond generation {}; left as is (the attempt is on branch failed/gen-{})", n, n);
            }
        }
        println!("generation {} rolled back to {}: {}", n, r, why);
    } else {
        println!("generation {} failed ({}), and there's no release to go back to", n, why);
    }
    Ok(())
}

fn on_probation() -> Option<u32> {
    generations().into_iter().find(|g| status_of(*g) == "probation")
}

fn confirm(n: Option<u32>) -> R<()> {
    let n = n.or_else(on_probation).ok_or("no generation is on probation")?;
    if status_of(n) != "probation" {
        return Err(format!("generation {} isn't on probation ({})", n, status_of(n)));
    }
    check()?;
    let token = format!("{}/{}", TOKENS, n);
    if fs::metadata(&token).is_ok() {
        // The watcher acts on it (and checks again itself).
        fs::write(&token, "confirm").map_err(|e| format!("{}: {}", token, e))?;
        println!("confirmation sent for generation {}", n);
        return Ok(());
    }
    need_root("gen confirm")?;
    keep(n, "confirmed by hand")
}

fn reject(n: Option<u32>, reason: &str) -> R<()> {
    let n = n.or_else(on_probation).ok_or("no generation is on probation")?;
    let token = format!("{}/{}", TOKENS, n);
    let reason: String = reason.chars().filter(|c| !c.is_control()).take(300).collect();
    if fs::metadata(&token).is_ok() {
        fs::write(&token, format!("reject {}", reason)).map_err(|e| format!("{}: {}", token, e))?;
        println!("rejection sent for generation {}", n);
        return Ok(());
    }
    need_root("gen reject")?;
    roll_back(n, &format!("rejected: {}", reason))
}

/// A new generation using release N's builds (all, or one component), so a
/// rollback is itself a checked change and can be undone.
fn rollback(n: Option<u32>, only: Option<&str>) -> R<()> {
    need_root("gen rollback")?;
    let cur = current().ok_or("no current generation")?;
    let target = match n {
        Some(n) => n,
        None => generations().into_iter().rev().find(|g| *g != cur && status_of(*g) == "confirmed").ok_or("no earlier release")?,
    };
    if status_of(target) != "confirmed" {
        return Err(format!("generation {} was never a release ({})", target, status_of(target)));
    }
    let (mut files, spec_text) = match only {
        None => (manifest(target), read(&format!("{}/spec", gen_dir(target)))),
        Some(c) => {
            let spec = spec_of(target)?;
            let (_, bin) = spec.components.get(c).ok_or(format!("generation {} has no component {}", target, c))?;
            let mut files = manifest(cur);
            let store = manifest(target).get(bin).cloned().ok_or(format!("generation {} has no build of {}", target, bin))?;
            files.insert(bin.clone(), store);
            (files, read(&format!("{}/spec", gen_dir(cur))))
        }
    };
    files.retain(|_, s| Path::new(s).exists());
    // Refuse before touching /src, so a refused rollback changes nothing.
    can_switch()?;
    let new = generations().last().copied().unwrap_or(0).saturating_add(1);
    let what = match only {
        Some(c) => format!("rollback of {} to generation {}", c, target),
        None => format!("rollback to generation {}", target),
    };
    // The source goes back too (as a new commit), so the next gen build
    // doesn't quietly rebuild what was rolled back.
    let target_commit = read(&format!("{}/commit", gen_dir(target)));
    if !git(&["status", "--porcelain"])?.trim().is_empty() {
        return Err("/src has uncommitted changes; commit them (gen build) or set them aside first".into());
    }
    let paths: Vec<String> = match only {
        None => vec![".".into()],
        Some(c) => {
            let spec = spec_of(target)?;
            let (pkg, _) = spec.components.get(c).ok_or(format!("generation {} has no component {}", target, c))?;
            let dir = workspace_packages().get(pkg).map(|(dir, _)| dir.clone()).ok_or(format!("no package {} in /src", pkg))?;
            vec![dir]
        }
    };
    if target_commit.is_empty() {
        return Err(format!("generation {} has no recorded commit", target));
    }
    for p in &paths {
        // --no-overlay: files added since the target generation go too.
        git(&["checkout", "--no-overlay", &target_commit, "--", p])?;
    }
    git(&["add", "-A"])?;
    if !git(&["status", "--porcelain"])?.trim().is_empty() {
        git(&["commit", "-q", "-m", &what])?;
    }
    let commit = git(&["rev-parse", "--short", "HEAD"])?.trim().to_string();
    make_generation(new, &files, &spec_text, &what, &commit)?;
    switch(Some(new), DEFAULT_PROBATION)
}

fn log() -> R<()> {
    let (cur, rel) = (current(), release());
    println!("{:>4}  {:<10} {:<9} message", "gen", "status", "commit");
    for n in generations().into_iter().rev().take(30) {
        let mark = if Some(n) == cur { "*" } else if Some(n) == rel { "r" } else { " " };
        let status = status_of(n);
        let short: String = status.chars().take(10).collect();
        println!("{:>3}{} {:<10} {:<9} {}", n, mark, short, read(&format!("{}/commit", gen_dir(n))), read(&format!("{}/message", gen_dir(n))));
        if status.starts_with("failed") {
            println!("       {}", status);
        }
    }
    println!("(* current, r last release)");
    Ok(())
}

fn status() -> R<()> {
    println!("current: {}", current().map(|n| n.to_string()).unwrap_or_else(|| "none".into()));
    println!("release: {}", release().map(|n| n.to_string()).unwrap_or_else(|| "none".into()));
    if let Some(p) = on_probation() {
        println!("generation {} is on probation", p);
    }
    Ok(())
}

/// Keep the last 10 releases, the current and anything on probation; delete
/// store paths nothing kept refers to.
fn gc() -> R<()> {
    need_root("gen gc")?;
    let gens = generations();
    let mut keep: Vec<u32> = gens.iter().rev().filter(|g| status_of(**g) == "confirmed").take(10).copied().collect();
    keep.extend(current());
    keep.extend(release());
    keep.extend(gens.iter().filter(|g| status_of(**g) == "probation" || status_of(**g) == "built"));
    let used: Vec<String> = keep.iter().flat_map(|g| manifest(*g).into_values()).collect();
    let mut freed: u32 = 0;
    for entry in fs::read_dir(STORE).map_err(|e| e.to_string())?.flatten() {
        let path = entry.path().to_string_lossy().into_owned();
        if !used.contains(&path) {
            if let Ok(d) = fs::read_dir(entry.path()) {
                for f in d.flatten() {
                    let _ = fs::set_permissions(f.path(), fs::Permissions::from_mode(0o755));
                }
            }
            let _ = fs::set_permissions(entry.path(), fs::Permissions::from_mode(0o755));
            let _ = fs::set_permissions(format!("{}/bin", path), fs::Permissions::from_mode(0o755));
            if fs::remove_dir_all(&path).is_ok() {
                freed = freed.saturating_add(1);
            }
        }
    }
    println!("gen gc: removed {} unused builds; kept generations {:?}", freed, keep);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_normalize() {
        assert_eq!(normalize("apps/term/../../gui"), "gui");
        assert_eq!(normalize("gen/../asta-sys"), "asta-sys");
    }
}
