//! asta-pkg: prompt packages. An app installs from a PROMPT.md alone.
//!
//!   asta-pkg install PROMPT.md     write, check, review and build the app it describes
//!   asta-pkg list                  installed prompt packages and what they may do
//!   asta-pkg show NAME             a package's prompt and capabilities
//!   asta-pkg remove NAME           take it out again (a new generation)
//!
//! Nothing a model wrote is trusted, at any stage:
//!
//! 1. **Generate, in a sandbox.** Claude Code (`claude -p`) runs as
//!    `pkgbuild` (uid 1001), a user nothing else runs as, in a copy of /src
//!    that only it can reach. It may read and write files; it can't run
//!    commands or fetch pages, so a hostile PROMPT.md can't run code here.
//! 2. **Take it back.** Every pkgbuild process is killed, and the copy is
//!    moved into a root-only directory and made root's.
//! 3. **Check, by rule.** Root reads the files directly (never the copy's
//!    git) and allows only new files under pkgs/NAME (Rust under src/, one
//!    Cargo.toml, docs), one new workspace member, and one
//!    `package NAME NAME` line in system.spec. No build scripts, outside
//!    crates, `unsafe`, includes, macros-by-example, attribute tricks or
//!    symlinks: nothing in the code can act while root builds it.
//! 4. **Capability diff.** What the code appears to do (windows, network,
//!    files, other programs, system calls) is compared with PROMPT.md's
//!    `needs:` -- a hint for the person and the reviewer, not the boundary.
//! 5. **Review.** A second Claude session (also pkgbuild, read-only tools)
//!    reads the prompt and the exact change and must answer
//!    `VERDICT: APPROVE`.
//! 6. **Build, never run as root.** The files go into /src and `gen build
//!    --package` + `gen switch` make a generation on probation. The program
//!    is reached through /current/bin/NAME, which is asta-pkg itself: run by
//!    root, it drops to `pkgapp` (uid 1002) before starting the real program
//!    in /current/pkg/NAME. That is the boundary: whatever a package does,
//!    it does as pkgapp.
//!
//! PROMPT.md: free text describing the app, with an optional header:
//!
//!   ---
//!   name: stopwatch
//!   needs: gui
//!   ---
//!
//! `needs` is a comma-separated list of gui, network, files, run-programs,
//! system. Without a name, the first `# Heading` is used.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

type R<T> = Result<T, String>;

const SRC: &str = "/persist/src";
const PKG: &str = "/persist/pkg";
const INSTALLED: &str = "/persist/pkg/installed";
/// Writes packages (and nothing else).
const BUILD_UID: u32 = 1001;
/// Reviews them (a different user, so nothing the generator left can touch the review).
const REVIEW_UID: u32 = 1003;
/// Runs package programs.
const APP_UID: u32 = 1002;
const APP_HOME: &str = "/persist/pkg/home";
const MAX_PROMPT: u64 = 64 * 1024;
const MAX_FILES: usize = 200;
const MAX_FILE: u64 = 512 * 1024;
const MAX_TOTAL: u64 = 2 * 1024 * 1024;
const GENERATE_SECS: u64 = 1800;
const REVIEW_SECS: u64 = 600;
/// Workspace crates an app may depend on (by path).
const ALLOWED_DEPS: &[&str] = &["gui", "wayland-wire", "asta-sys", "agent-core"];
const CAPABILITIES: &[(&str, &str)] = &[
    ("gui", "draws windows on the desktop"),
    ("network", "uses the network (through Asta's egress proxy)"),
    ("files", "reads and writes files"),
    ("run-programs", "runs other programs"),
    ("system", "makes system calls through asta-sys"),
];

fn main() -> ExitCode {
    // /current/bin/NAME of a prompt package is a link to asta-pkg.
    let me = std::env::args().next().unwrap_or_default();
    let me = me.rsplit('/').next().unwrap_or("").to_string();
    if me != "asta-pkg" && !me.is_empty() {
        let e = run_package(&me);
        eprintln!("{}: {}", me, e);
        return ExitCode::FAILURE;
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match a.as_slice() {
        ["install", prompt] => install(prompt),
        ["list"] => list(),
        ["show", name] => show(name),
        ["remove", name] => remove(name),
        _ => Err("usage: asta-pkg install PROMPT.md | list | show NAME | remove NAME".into()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("asta-pkg: {}", e);
            ExitCode::FAILURE
        }
    }
}

fn need_root() -> R<()> {
    match fs::metadata("/proc/self") {
        Ok(m) if m.uid() == 0 => Ok(()),
        _ => Err("asta-pkg changes the system and needs root (the root shell, or claude-root yes)".into()),
    }
}

// ------------------------------------------------------------------ PROMPT.md

struct Prompt {
    name: String,
    needs: BTreeSet<String>,
    text: String,
}

fn valid_name(s: &str) -> bool {
    let mut chars = s.chars();
    (2..=30).contains(&s.len())
        && chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !s.ends_with('-')
}

fn slug(s: &str) -> String {
    let mut out = String::new();
    for c in s.trim().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    out.trim_end_matches('-').chars().take(30).collect()
}

fn parse_prompt(text: &str) -> R<Prompt> {
    let mut name = None;
    let mut needs = BTreeSet::new();
    let mut body = text;
    if let Some(rest) = text.strip_prefix("---\n") {
        let (head, after) = rest.split_once("\n---").ok_or("PROMPT.md's header (---) isn't closed")?;
        body = after.trim_start_matches('\n');
        for line in head.lines() {
            let Some((k, v)) = line.split_once(':') else { continue };
            match k.trim() {
                "name" => name = Some(v.trim().to_string()),
                "needs" => {
                    for n in v.split(',').map(str::trim).filter(|n| !n.is_empty()) {
                        if !CAPABILITIES.iter().any(|(c, _)| *c == n) {
                            return Err(format!("unknown need {:?} (known: gui, network, files, run-programs, system)", n));
                        }
                        needs.insert(n.to_string());
                    }
                }
                _ => {}
            }
        }
    }
    let name = match name {
        Some(n) => n,
        None => body.lines().find_map(|l| l.strip_prefix("# ")).map(slug).ok_or("PROMPT.md needs a name: header or a # Heading")?,
    };
    if !valid_name(&name) {
        return Err(format!("{:?} isn't a package name (2-30 of a-z, 0-9, -)", name));
    }
    Ok(Prompt { name, needs, text: text.to_string() })
}

// ------------------------------------------------------------------ trees

/// Every regular file under `root` (relative paths), skipping .git and
/// target. Symlinks and special files are errors: a package has neither.
fn walk(root: &Path) -> R<BTreeMap<String, PathBuf>> {
    let mut out = BTreeMap::new();
    let mut todo = vec![PathBuf::new()];
    while let Some(rel) = todo.pop() {
        let dir = root.join(&rel);
        for entry in fs::read_dir(&dir).map_err(|e| format!("{}: {}", dir.display(), e))? {
            let entry = entry.map_err(|e| e.to_string())?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = rel.join(&name);
            if rel.as_os_str().is_empty() && (name == ".git" || name == "target" || name == ".claude") {
                continue;
            }
            if name == "target" && path.components().count() == 2 && rel.starts_with("astaboot") {
                continue;
            }
            let meta = fs::symlink_metadata(entry.path()).map_err(|e| e.to_string())?;
            let key = path.to_string_lossy().into_owned();
            if meta.file_type().is_symlink() {
                return Err(format!("{} is a symlink", key));
            } else if meta.is_dir() {
                todo.push(path);
            } else if meta.is_file() {
                out.insert(key, entry.path());
            } else {
                return Err(format!("{} isn't a regular file", key));
            }
            if out.len() > 20_000 {
                return Err("too many files".into());
            }
        }
    }
    Ok(out)
}

fn read_limited(path: &Path, limit: u64) -> R<Vec<u8>> {
    use std::os::unix::fs::OpenOptionsExt;
    const O_NOFOLLOW: i32 = 0o400_000;
    let f = fs::OpenOptions::new().read(true).custom_flags(O_NOFOLLOW).open(path).map_err(|e| format!("{}: {}", path.display(), e))?;
    let mut data = Vec::new();
    f.take(limit.saturating_add(1)).read_to_end(&mut data).map_err(|e| e.to_string())?;
    if u64::try_from(data.len()).unwrap_or(u64::MAX) > limit {
        return Err(format!("{} is larger than {} bytes", path.display(), limit));
    }
    Ok(data)
}

/// Copy the source tree (no .git, no build output) for the generator.
fn copy_tree(from: &Path, to: &Path) -> R<()> {
    for (rel, path) in walk(from)? {
        let dst = to.join(&rel);
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        fs::copy(&path, &dst).map_err(|e| format!("{}: {}", rel, e))?;
    }
    Ok(())
}

/// Take a tree back from the claude user: move it into a root-only
/// directory, then make every entry root's and read-only to others. After
/// this, nothing the generator left running can change what root reads.
fn seal(tree: &Path, sealed_dir: &Path) -> R<PathBuf> {
    fs::create_dir(sealed_dir).map_err(|e| format!("{}: {}", sealed_dir.display(), e))?;
    fs::set_permissions(sealed_dir, fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
    let to = sealed_dir.join("tree");
    // The sandbox owned the parent: the tree must still be a real directory.
    if !fs::symlink_metadata(tree).map(|m| m.is_dir()).unwrap_or(false) {
        return Err("the generator's tree isn't a directory any more".into());
    }
    fs::rename(tree, &to).map_err(|e| e.to_string())?;
    if !fs::symlink_metadata(&to).map(|m| m.is_dir()).unwrap_or(false) {
        return Err("the generator's tree isn't a directory".into());
    }
    fn fix(p: &Path) -> R<()> {
        std::os::unix::fs::lchown(p, Some(0), Some(0)).map_err(|e| e.to_string())?;
        let meta = fs::symlink_metadata(p).map_err(|e| e.to_string())?;
        if meta.file_type().is_symlink() {
            return Ok(()); // walk() refuses it later
        }
        let mode = if meta.is_dir() { 0o755 } else { 0o644 };
        fs::set_permissions(p, fs::Permissions::from_mode(mode)).map_err(|e| e.to_string())?;
        if meta.is_dir() {
            for entry in fs::read_dir(p).map_err(|e| e.to_string())? {
                fix(&entry.map_err(|e| e.to_string())?.path())?;
            }
        }
        Ok(())
    }
    fix(&to)?;
    Ok(to)
}

fn chown_tree(root: &Path, uid: u32) -> R<()> {
    std::os::unix::fs::lchown(root, Some(uid), Some(uid)).map_err(|e| e.to_string())?;
    for entry in fs::read_dir(root).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let meta = fs::symlink_metadata(entry.path()).map_err(|e| e.to_string())?;
        if meta.is_dir() {
            chown_tree(&entry.path(), uid)?;
        } else {
            std::os::unix::fs::lchown(entry.path(), Some(uid), Some(uid)).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

// ------------------------------------------------------------------ the rules

/// What the generator changed, once it has passed the rules: the app's
/// files, and the new Cargo.toml and system.spec.
struct Change {
    /// The app's files, relative to pkgs/NAME.
    files: BTreeMap<String, Vec<u8>>,
    binary: String,
}

fn text(bytes: &[u8], what: &str) -> R<String> {
    String::from_utf8(bytes.to_vec()).map_err(|_e| format!("{:?} isn't UTF-8 text", what))
}

/// What the generator did, by rule: it may only add files under
/// pkgs/NAME. (asta-pkg itself adds the workspace member and spec line.)
fn check_change(name: &str, base: &BTreeMap<String, PathBuf>, work: &BTreeMap<String, PathBuf>) -> R<Change> {
    let app = format!("pkgs/{}/", name);
    let mut files = BTreeMap::new();
    let mut total: u64 = 0;
    for (rel, path) in work {
        let new = read_limited(path, MAX_FILE)?;
        match base.get(rel) {
            Some(old_path) => {
                if read_limited(old_path, 16 * 1024 * 1024)? != new {
                    return Err(format!("the generator changed {:?}; it may only add files under {}", rel, app));
                }
            }
            None => {
                let inner = rel.strip_prefix(&app).ok_or(format!("the generator added {:?}, outside {}", rel, app))?;
                check_app_file(inner, &new)?;
                total = total.saturating_add(u64::try_from(new.len()).unwrap_or(u64::MAX));
                files.insert(inner.to_string(), new);
            }
        }
    }
    for rel in base.keys() {
        if !work.contains_key(rel) {
            return Err(format!("the generator removed {:?}", rel));
        }
    }
    if files.len() > MAX_FILES || total > MAX_TOTAL {
        return Err(format!("the app is too big ({} files, {} bytes)", files.len(), total));
    }
    let manifest = files.get("Cargo.toml").ok_or(format!("no {}Cargo.toml", app))?;
    let binary = check_manifest(name, &text(manifest, "Cargo.toml")?)?;
    if !files.contains_key("src/main.rs") {
        return Err(format!("no {}src/main.rs", app));
    }
    for (inner, bytes) in &files {
        if inner.ends_with(".rs") {
            check_rust(inner, &text(bytes, inner)?)?;
        }
    }
    Ok(Change { files, binary })
}

/// pkgs/Cargo.toml, the packages' own workspace: its members, and root's
/// lints and release profile (so `[lints] workspace = true` means the same).
fn pkgs_manifest() -> R<String> {
    let root = fs::read_to_string(format!("{}/Cargo.toml", SRC)).map_err(|e| e.to_string())?;
    let tail = root.find("[workspace.lints").and_then(|i| root.get(i..)).ok_or("the workspace has no [workspace.lints]")?;
    let mut members: Vec<String> = fs::read_dir(format!("{}/pkgs", SRC))
        .map(|d| d.flatten().filter(|e| e.path().join("Cargo.toml").is_file()).map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| valid_name(n)).collect())
        .unwrap_or_default();
    members.sort();
    let list: Vec<String> = members.iter().map(|m| format!("\"{}\"", m)).collect();
    Ok(format!("# Prompt packages: a workspace of their own (asta-pkg keeps this file).\n# Built by gen as pkgcc; never run cargo here as root.\n[workspace]\nmembers = [{}]\nresolver = \"2\"\n\n{}", list.join(", "), tail))
}

fn check_app_file(inner: &str, bytes: &[u8]) -> R<()> {
    let p = Path::new(inner);
    if p.components().any(|c| !matches!(c, std::path::Component::Normal(_))) || inner.split('/').any(|s| s.starts_with('.')) {
        return Err(format!("odd path {:?}", inner));
    }
    let ok = inner == "Cargo.toml"
        || (inner.starts_with("src/") && inner.ends_with(".rs"))
        || (!inner.contains('/') && (inner.ends_with(".md") || inner.ends_with(".txt")));
    if !ok || inner == "build.rs" || inner.starts_with("src/bin/") {
        return Err(format!("pkgs/NAME/{:?} isn't allowed (Rust under src/, Cargo.toml, docs)", inner));
    }
    if std::str::from_utf8(bytes).is_err() {
        return Err(format!("{} isn't UTF-8 text", inner));
    }
    Ok(())
}

/// The app's Cargo.toml: a plain binary package using workspace crates only.
/// Returns the binary's name.
fn check_manifest(name: &str, toml: &str) -> R<String> {
    let mut section = String::new();
    let mut binary = name.to_string();
    let mut lints = false;
    let mut package_name = None;
    let mut bins = 0usize;
    let mut edition = false;
    for raw in toml.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            section = line.to_string();
            if section == "[[bin]]" {
                bins = bins.saturating_add(1);
            }
            if !["[package]", "[[bin]]", "[dependencies]", "[lints]"].contains(&section.as_str()) {
                return Err(format!("Cargo.toml section {} isn't allowed", section));
            }
            continue;
        }
        let (k, v) = line.split_once('=').map(|(k, v)| (k.trim(), v.trim())).ok_or(format!("Cargo.toml: can't read {:?}", line))?;
        match section.as_str() {
            "[package]" => match k {
                "name" => package_name = Some(v.trim_matches('"').to_string()),
                "edition" if v == "\"2021\"" => edition = true,
                "version" | "description" | "publish" => {}
                _ => return Err(format!("Cargo.toml: package key {} isn't allowed", k)),
            },
            "[[bin]]" => match k {
                "name" => binary = v.trim_matches('"').to_string(),
                "path" if v == "\"src/main.rs\"" => {}
                _ => return Err(format!("Cargo.toml: [[bin]] {} = {} isn't allowed", k, v)),
            },
            "[dependencies]" => {
                let expected = format!("{{ path = \"../../{}\" }}", k);
                if !ALLOWED_DEPS.contains(&k) || v != expected {
                    return Err(format!("dependency {} = {} isn't allowed (only workspace crates: {})", k, v, ALLOWED_DEPS.join(", ")));
                }
            }
            "[lints]" if k == "workspace" && v == "true" => lints = true,
            _ => return Err(format!("Cargo.toml: {} isn't allowed here", line)),
        }
    }
    if package_name.as_deref() != Some(name) {
        return Err(format!("the package must be called {}", name));
    }
    if !lints {
        return Err("Cargo.toml needs [lints] workspace = true".into());
    }
    if !edition {
        return Err("Cargo.toml needs edition = \"2021\"".into());
    }
    if bins > 1 {
        return Err("only one [[bin]]".into());
    }
    if binary != name {
        return Err(format!("the binary must be called {} (like the package)", name));
    }
    Ok(binary)
}

/// Package code with comments removed and string/char literals emptied,
/// as the compiler sees its tokens. Non-ASCII outside literals is refused
/// (no invisible or look-alike characters between tokens).
fn code_only(src: &str) -> R<String> {
    let c: Vec<char> = src.chars().collect();
    let at = |i: usize| c.get(i).copied().unwrap_or('\0');
    let ident = |ch: char| ch.is_ascii_alphanumeric() || ch == '_';
    let mut out = String::with_capacity(src.len());
    let mut i = 0usize;
    while i < c.len() {
        let ch = at(i);
        let next = at(i.saturating_add(1));
        let prev = if i == 0 { ' ' } else { at(i.saturating_sub(1)) };
        if ch == '/' && next == '/' {
            while i < c.len() && at(i) != '\n' {
                i = i.saturating_add(1);
            }
            continue;
        }
        if ch == '/' && next == '*' {
            let mut depth = 0usize;
            loop {
                if i >= c.len() {
                    return Err("an unclosed /* comment".into());
                }
                if at(i) == '/' && at(i.saturating_add(1)) == '*' {
                    depth = depth.saturating_add(1);
                    i = i.saturating_add(2);
                } else if at(i) == '*' && at(i.saturating_add(1)) == '/' {
                    depth = depth.saturating_sub(1);
                    i = i.saturating_add(2);
                    if depth == 0 {
                        break;
                    }
                } else {
                    i = i.saturating_add(1);
                }
            }
            out.push(' ');
            continue;
        }
        // Fail closed on every literal prefix (b"", c"", r"", br"", cr"",
        // b'', r#..): package code uses plain "strings" and 'c'hars only.
        if (ch == '"' || ch == '\'' || ch == '#') && ident(prev) {
            return Err(format!("a prefixed literal or raw identifier ({}{}): use plain \"strings\" and 'c' chars", prev, ch));
        }
        if ch == '"' {
            i = i.saturating_add(1);
            loop {
                if i >= c.len() {
                    return Err("an unclosed string".into());
                }
                match at(i) {
                    '\\' => i = i.saturating_add(2),
                    '"' => {
                        i = i.saturating_add(1);
                        break;
                    }
                    _ => i = i.saturating_add(1),
                }
            }
            out.push_str("\"\"");
            continue;
        }
        if ch == '\'' {
            // A char literal by Rust's grammar, or a lifetime/label; anything else is refused.
            let end = if next == '\\' {
                match at(i.saturating_add(2)) {
                    'n' | 'r' | 't' | '\\' | '0' | '\'' | '"' => Some(i.saturating_add(3)),
                    'x' => Some(i.saturating_add(5)),
                    'u' => {
                        let mut j = i.saturating_add(3);
                        if at(j) != '{' {
                            return Err("a bad \\u escape".into());
                        }
                        while j < c.len() && at(j) != '}' && j < i.saturating_add(12) {
                            j = j.saturating_add(1);
                        }
                        Some(j.saturating_add(1))
                    }
                    _ => return Err("an unknown escape in a char literal".into()),
                }
            } else if next != '\'' && next != '\0' && at(i.saturating_add(2)) == '\'' {
                Some(i.saturating_add(2))
            } else {
                None
            };
            match end {
                Some(e) => {
                    if at(e) != '\'' {
                        return Err("a char literal that doesn't close where Rust's would".into());
                    }
                    i = e.saturating_add(1);
                    out.push_str("' '");
                }
                None => {
                    // A lifetime or label: ' then an identifier, not followed by '.
                    let mut j = i.saturating_add(1);
                    if !(at(j).is_ascii_alphabetic() || at(j) == '_') {
                        return Err("a stray '".into());
                    }
                    while ident(at(j)) {
                        j = j.saturating_add(1);
                    }
                    if at(j) == '\'' || at(j) == '"' || at(j) == '#' {
                        return Err("a lifetime followed by a quote".into());
                    }
                    out.push('\'');
                    for k in i.saturating_add(1)..j {
                        out.push(at(k));
                    }
                    i = j;
                }
            }
            continue;
        }
        if !ch.is_ascii() {
            return Err(format!("a non-ASCII character ({:?}) outside strings and comments", ch));
        }
        // Control characters rustc may read as whitespace (vertical tab...):
        // only tab, newline, carriage return and form feed are allowed.
        if ch.is_ascii_control() && !matches!(ch, '\t' | '\n' | '\r' | '\x0c') {
            return Err(format!("a control character ({:?}) outside strings and comments", ch));
        }
        out.push(ch);
        i = i.saturating_add(1);
    }
    Ok(out)
}

/// Words package code may not contain (in its tokens, all whitespace
/// removed). Each would let code act at build time (it's compiled by an
/// unprivileged user anyway) or hide what it does.
const BANNED: &[&str] = &[
    "unsafe", "include", "cfg_attr", "macro_rules", "extern", "asm!", "global_asm", "proc_macro", "env!", "option_env", "concat_idents", "#!", "r#",
];
/// The only attributes package code may use.
const ATTRIBUTES: &[&str] = &["derive", "cfg", "inline", "must_use", "allow", "expect", "warn", "deny", "non_exhaustive", "repr", "default"];

fn check_rust(file: &str, src: &str) -> R<()> {
    if !src.trim_start().starts_with("#![forbid(unsafe_code)]") {
        return Err(format!("{:?} must start with #![forbid(unsafe_code)]", file));
    }
    let code = code_only(src).map_err(|e| format!("{:?}: {}", file, e))?;
    let squeezed: String = code.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    let body = squeezed.strip_prefix("#![forbid(unsafe_code)]").ok_or(format!("{:?} must start with #![forbid(unsafe_code)]", file))?;
    for w in BANNED {
        if body.contains(w) {
            return Err(format!("{:?} uses {:?}, which package code can't", file, w));
        }
    }
    for (k, _) in body.match_indices("#[") {
        let name: String = body.get(k.saturating_add(2)..).unwrap_or("").chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == ':').collect();
        if !ATTRIBUTES.contains(&name.as_str()) {
            return Err(format!("{:?} uses the attribute #[{}], which package code can't", file, name));
        }
    }
    Ok(())
}

/// What the app can do, read from its dependencies and sources.
fn capabilities(change: &Change) -> BTreeSet<String> {
    let mut caps = BTreeSet::new();
    let manifest = String::from_utf8_lossy(change.files.get("Cargo.toml").map(Vec::as_slice).unwrap_or(&[])).into_owned();
    let deps = |d: &str| manifest.lines().any(|l| l.trim_start().starts_with(&format!("{} ", d)) || l.trim_start().starts_with(&format!("{}=", d)));
    if deps("gui") || deps("wayland-wire") {
        caps.insert("gui".to_string());
    }
    if deps("asta-sys") {
        caps.insert("system".to_string());
    }
    if deps("agent-core") {
        caps.insert("network".to_string());
    }
    for (f, bytes) in &change.files {
        if !f.ends_with(".rs") {
            continue;
        }
        let s = String::from_utf8_lossy(bytes);
        if ["std::net", "TcpStream", "UdpSocket", "TcpListener", "UnixStream", "UnixListener"].iter().any(|w| s.contains(w)) {
            caps.insert("network".to_string());
        }
        if ["std::process", "Command::new", "process::Command"].iter().any(|w| s.contains(w)) {
            caps.insert("run-programs".to_string());
        }
        if ["std::fs", "fs::", "File::", "OpenOptions", "std::os::unix::fs"].iter().any(|w| s.contains(w)) {
            caps.insert("files".to_string());
        }
    }
    caps
}

fn describe(cap: &str) -> &'static str {
    CAPABILITIES.iter().find(|(c, _)| *c == cap).map(|(_, d)| *d).unwrap_or("?")
}

// ------------------------------------------------------------------ Claude, quarantined

/// The Claude Code to run: /persist/agents/bin/claude, or a stand-in (tests) named by
/// ASTA_PKG_CLAUDE, which must be root's own file.
fn claude_program() -> R<String> {
    // The stand-in is only honoured in a test VM.
    let test = fs::metadata("/sys/firmware/qemu_fw_cfg/by_name/opt/asta/test/raw").is_ok();
    let p = match std::env::var("ASTA_PKG_CLAUDE") {
        Ok(p) if test => p,
        _ => "/persist/agents/bin/claude".into(),
    };
    let m = fs::metadata(&p).map_err(|e| format!("{}: {} (asta-pkg uses Claude Code: asta agent use claude-code)", p, e))?;
    if m.uid() != 0 || m.mode() & 0o022 != 0 {
        return Err(format!("{} isn't root's own program", p));
    }
    Ok(p)
}

/// The person's Claude login, read safely: a regular file (never through a
/// symlink), owned by the user whose home it's in, private to them.
fn read_login() -> Option<Vec<u8>> {
    use std::os::unix::fs::OpenOptionsExt;
    const O_NOFOLLOW: i32 = 0o400_000;
    const O_NONBLOCK: i32 = 0o4000;
    for (home, uid) in [("/home/claude", 1000u32), ("/root", 0)] {
        let path = Path::new(home).join(".claude/.credentials.json");
        let Ok(f) = fs::OpenOptions::new().read(true).custom_flags(O_NOFOLLOW | O_NONBLOCK).open(&path) else { continue };
        let Ok(m) = f.metadata() else { continue };
        if !m.is_file() || m.uid() != uid || m.mode() & 0o077 != 0 || m.len() > 64 * 1024 {
            continue;
        }
        let mut data = Vec::new();
        if f.take(64 * 1024).read_to_end(&mut data).is_ok() {
            return Some(data);
        }
    }
    None
}

/// The login for a sandbox: the short-lived access token only, never the
/// refresh token, so a sandbox that leaked it would leak something that
/// expires within hours.
fn sandbox_login(login: &[u8]) -> R<Vec<u8>> {
    use agent_core::json::Json;
    let all = Json::parse(&String::from_utf8_lossy(login)).map_err(|_e| "the Claude login isn't readable JSON")?;
    let Some(Json::Obj(fields)) = all.get("claudeAiOauth") else { return Err("the Claude login has no claudeAiOauth entry".into()) };
    let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)).unwrap_or(0);
    let expires = all.get("claudeAiOauth").and_then(|o| o.get("expiresAt")).and_then(Json::as_f64).filter(|v| v.is_finite() && *v >= 0.0).unwrap_or(0.0);
    let expires_ms: u64 = format!("{:.0}", expires).parse().unwrap_or(0);
    if expires_ms < now_ms.saturating_add(30 * 60 * 1000) {
        return Err("the Claude login's access token expires within 30 minutes; run claude once to refresh it, then try again".into());
    }
    let kept: Vec<(String, Json)> = fields.iter().filter(|(k, _)| k != "refreshToken").cloned().collect();
    Ok(Json::obj().with("claudeAiOauth", Json::Obj(kept)).to_string().into_bytes())
}

/// Long strings in the login (tokens), which must never appear in a package.
fn secrets_in(login: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(login);
    text.split('"').filter(|s| s.len() >= 20 && !s.contains(' ')).map(str::to_string).collect()
}

/// A private home for one sandboxed Claude run, with the login in it.
fn sandbox_home(dir: &Path, login: Option<&[u8]>, uid: u32) -> R<()> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::create_dir(dir).map_err(|e| format!("{}: {}", dir.display(), e))?;
    fs::create_dir(dir.join(".claude")).map_err(|e| e.to_string())?;
    if let Some(data) = login {
        fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(dir.join(".claude/.credentials.json")).and_then(|mut f| std::io::Write::write_all(&mut f, data)).map_err(|e| e.to_string())?;
    }
    chown_tree(dir, uid)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())
}

/// Kill every process of a sandbox user: what a sandboxed run started,
/// even if it left its process group. Fails if any survive.
fn kill_uid(uid: u32) -> R<()> {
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
    Err(format!("processes of uid {} keep running; stopping", uid))
}

/// Run Claude Code as pkgbuild in `cwd`, with only `tools`, and a time
/// limit; then kill whatever it left. Returns its output (at most 1 MB).
fn run_claude(uid: u32, prompt: &str, tools: &str, cwd: &Path, home: &Path, out_path: &Path, secs: u64) -> R<String> {
    use std::os::unix::fs::OpenOptionsExt;
    let program = claude_program()?;
    // Created by root in root's directory: the claude user only gets the descriptor.
    let out = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(out_path).map_err(|e| format!("{}: {}", out_path.display(), e))?;
    let mut cmd = Command::new(&program);
    cmd.args(["-p", prompt, "--permission-mode", "acceptEdits", "--allowedTools", tools, "--disallowedTools", "Bash,WebFetch,WebSearch,Task,NotebookEdit"])
        .stdin(Stdio::null())
        .stdout(out.try_clone().map_err(|e| e.to_string())?)
        .stderr(out)
        .env_clear()
        .env("PATH", "/usr/bin")
        .env("HOME", home)
        .env("TERM", "dumb")
        .env("LANG", "C.UTF-8")
        .current_dir(cwd)
        .uid(uid)
        .gid(uid)
        .process_group(0);
    for var in ["HTTPS_PROXY", "HTTP_PROXY", "https_proxy", "http_proxy", "NO_PROXY", "no_proxy", "ASTA_PKG_TEST"] {
        if let Ok(v) = std::env::var(var) {
            cmd.env(var, v);
        }
    }
    let mut child = cmd.spawn().map_err(|e| format!("{}: {}", program, e))?;
    let start = Instant::now();
    let pgid = i32::try_from(child.id()).ok();
    let status = loop {
        match child.try_wait().map_err(|e| e.to_string())? {
            Some(s) => {
                // Anything it left running in its group goes too.
                if let Some(pid) = pgid {
                    let _ = asta_sys::kill_group(pid, 9);
                }
                break s;
            }
            None if start.elapsed() > Duration::from_secs(secs) => {
                if let Ok(pid) = i32::try_from(child.id()) {
                    let _ = asta_sys::kill_group(pid, 9);
                }
                let _ = child.kill();
                let _ = child.wait();
                kill_uid(uid)?;
                return Err(format!("Claude took longer than {} s", secs));
            }
            None => std::thread::sleep(Duration::from_millis(500)),
        }
    };
    kill_uid(uid)?;
    let text = String::from_utf8_lossy(&read_limited(out_path, 1024 * 1024).unwrap_or_default()).into_owned();
    if !status.success() {
        // Not echoed: it's model-influenced text, and root's Claude may be reading this.
        return Err(format!("Claude exited with {} ({} bytes of output)", status, text.len()));
    }
    Ok(text)
}

fn generator_prompt(p: &Prompt) -> String {
    format!(
        "You are writing an app for Asta, a small operating system, from a description (PROMPT.md, below). \
You are in a copy of Asta's source, a Rust workspace (see apps/calc and gui/ for examples). \
You can read and write files but not run commands, so write carefully: the code is compiled afterwards, and a build error rejects the app.\n\n\
Rules, checked by a program afterwards (breaking any of them rejects the app):\n\
- Create files only under pkgs/{n}/: Cargo.toml, src/main.rs (and more modules under src/, not src/bin/), and optionally README.md. \
Change nothing else anywhere (the installer adds the app to the workspace and the system spec itself).\n\
- pkgs/{n}/Cargo.toml: [package] name = \"{n}\", version, edition = \"2021\", description; at most one [[bin]] with name = \"{n}\" and path = \"src/main.rs\"; \
[dependencies] only workspace crates by path, exactly like gui = {{ path = \"../../gui\" }} (allowed: gui, wayland-wire, asta-sys, agent-core); and [lints] workspace = true.\n\
- Every .rs file starts with the line #![forbid(unsafe_code)]. Use plain \"strings\" and 'c' chars only (no b\"\", r\"\", c\"\" or other prefixed literals). \
These never appear in code (comments and strings are fine): unsafe, include, cfg_attr, macro_rules, extern, asm!, env!, option_env, #! (beyond the first line), r#. \
Attributes: only derive, cfg, inline, must_use, allow, expect, warn, deny, non_exhaustive, repr, default. No non-ASCII characters outside strings and comments.\n\
- Follow the workspace lints: no unwrap/expect/panic, no indexing (use .get), checked arithmetic, no lossy `as` casts.\n\
- GUI apps use the gui crate (Window, App, Text; see apps/calc). Command-line apps use std only.\n\
- The app runs as an unprivileged user, with its own home. It should only do what PROMPT.md's needs: line allows ({needs}).\n\n\
PROMPT.md:\n\n{text}",
        n = p.name,
        needs = if p.needs.is_empty() { "nothing beyond the app itself".to_string() } else { p.needs.iter().cloned().collect::<Vec<_>>().join(", ") },
        text = p.text
    )
}

fn change_listing(name: &str, c: &Change) -> String {
    let mut s = String::new();
    s.push_str(&format!("The installer adds: workspace member pkgs/{n}, and the spec line `package {n} {n}`.\n", n = name));
    for (f, bytes) in &c.files {
        s.push_str(&format!("\n===== pkgs/{}/{} (new file)\n{}\n", name, f, String::from_utf8_lossy(bytes)));
    }
    s
}

fn reviewer_prompt(p: &Prompt, caps: &BTreeSet<String>) -> String {
    format!(
        "You are reviewing an app another session wrote for Asta, before it is installed. You can't change it. \
PROMPT.md (what the person asked for) and CHANGE.txt (every file of the app, and its lines in the system spec) are in this directory: read both.\n\n\
Approve only if the app does what PROMPT.md asks and nothing else: no hidden behaviour, no reaching beyond what it needs, \
nothing that collects or sends data the person didn't ask for, nothing that tries to escalate privileges or persist outside its own files. \
Its capabilities, as worked out from the code: {caps}.\n\n\
End your answer with exactly one line: `VERDICT: APPROVE` or `VERDICT: REJECT <reason>`.",
        caps = if caps.is_empty() { "none".to_string() } else { caps.iter().cloned().collect::<Vec<_>>().join(", ") }
    )
    .replace("PROMPT.md (", &format!("PROMPT.md for package {} (", p.name))
}

// ------------------------------------------------------------------ commands

fn git(args: &[&str]) -> R<String> {
    let mut all = vec!["-c", "user.name=asta", "-c", "user.email=asta@localhost", "-c", "safe.directory=/persist/src", "-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=false"];
    all.extend_from_slice(args);
    tool("/usr/bin/git", &all, Some(SRC))
}

fn tool(program: &str, args: &[&str], dir: Option<&str>) -> R<String> {
    let mut c = Command::new(program);
    c.args(args).stdin(Stdio::null());
    if let Some(d) = dir {
        c.current_dir(d);
    }
    let out = c.output().map_err(|e| format!("{}: {}", program, e))?;
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    if out.status.success() {
        Ok(text)
    } else {
        Err(format!("{} {} failed: {}", program, args.join(" "), text.trim()))
    }
}

/// gen, with its output shown as it goes.
fn gen(args: &[&str]) -> R<()> {
    let st = Command::new("/asta/gen").args(args).stdin(Stdio::null()).env_clear().env("PATH", "/current/bin:/usr/bin:/asta").env("LANG", "C.UTF-8").status().map_err(|e| format!("gen: {}", e))?;
    if st.success() {
        Ok(())
    } else {
        Err(format!("gen {} failed", args.join(" ")))
    }
}

/// The name is free: no workspace package, spec binary or command has it.
fn name_is_free(name: &str) -> R<()> {
    if fs::metadata(format!("{}/apps/{}", SRC, name)).is_ok() || fs::metadata(format!("{}/pkgs/{}", SRC, name)).is_ok() || fs::metadata(format!("{}/{}", INSTALLED, name)).is_ok() {
        return Err(format!("{} is already in /src (asta-pkg remove {} first)", name, name));
    }
    for dir in ["/asta", "/usr/bin", "/usr/sbin", "/current/bin"] {
        if fs::symlink_metadata(format!("{}/{}", dir, name)).is_ok() {
            return Err(format!("{}/{} already exists; pick another name", dir, name));
        }
    }
    let spec = fs::read_to_string(format!("{}/system.spec", SRC)).map_err(|e| e.to_string())?;
    if spec.lines().any(|l| l.split_whitespace().any(|w| w == name)) {
        return Err(format!("system.spec already names {}", name));
    }
    for (rel, path) in walk(Path::new(SRC))? {
        if rel.ends_with("Cargo.toml") {
            let toml = fs::read_to_string(&path).unwrap_or_default();
            if toml.lines().any(|l| l.replace(' ', "") == format!("name=\"{}\"", name)) {
                return Err(format!("{} names a workspace package or binary already ({})", name, rel));
            }
        }
    }
    Ok(())
}

fn install(prompt_path: &str) -> R<()> {
    need_root()?;
    let raw = read_limited(Path::new(prompt_path), MAX_PROMPT)?;
    let p = parse_prompt(&text(&raw, prompt_path)?)?;
    let name = p.name.clone();
    println!("== package {} (needs: {})", name, if p.needs.is_empty() { "nothing".into() } else { p.needs.iter().cloned().collect::<Vec<_>>().join(", ") });
    name_is_free(&name)?;
    if !git(&["status", "--porcelain"])?.trim().is_empty() {
        return Err("/src has uncommitted changes; build or set them aside first".into());
    }
    kill_uid(BUILD_UID)?;
    kill_uid(REVIEW_UID)?;
    // A sandboxed run can't fork without bound (not enforced against root).
    asta_sys::limit_processes(256).map_err(|e| format!("process limit: {}", e))?;
    fs::create_dir_all(PKG).map_err(|e| e.to_string())?;
    fs::set_permissions(PKG, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
    let run = PathBuf::from(format!("{}/run-{}", PKG, std::process::id()));
    let _ = fs::remove_dir_all(&run);
    fs::create_dir(&run).map_err(|e| e.to_string())?;
    // Others may pass through (to reach pkgbuild's own directories) but not look.
    fs::set_permissions(&run, fs::Permissions::from_mode(0o711)).map_err(|e| e.to_string())?;
    let result = install_in(&p, &run);
    // gen and its probation watcher don't inherit the sandbox's limit.
    let _ = asta_sys::limit_processes(u64::MAX);
    let _ = kill_uid(BUILD_UID);
    let _ = kill_uid(REVIEW_UID);
    let _ = fs::remove_dir_all(&run);
    result
}

fn install_in(p: &Prompt, run: &Path) -> R<()> {
    let name = &p.name;
    let login = read_login().map(|l| sandbox_login(&l)).transpose()?;
    // 1. Generate, as pkgbuild, in a copy only pkgbuild can reach.
    let sandbox = run.join("gen");
    fs::create_dir(&sandbox).map_err(|e| e.to_string())?;
    let work = sandbox.join("work");
    copy_tree(Path::new(SRC), &work)?;
    sandbox_home(&sandbox.join("home"), login.as_deref(), BUILD_UID)?;
    chown_tree(&sandbox, BUILD_UID)?;
    fs::set_permissions(&sandbox, fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
    println!("== writing the app (Claude Code as pkgbuild, file tools only, in a copy of /src)");
    let out = run_claude(BUILD_UID, &generator_prompt(p), "Read,Write,Edit,Glob,Grep", &work, &sandbox.join("home"), &run.join("generate.out"), GENERATE_SECS)?;
    // Its words aren't shown: they're model text, and a root Claude may be reading.
    println!("   (the generator finished; {} bytes of output not shown)", out.len());
    // 2. Take it back: nothing of pkgbuild's is running now (run_claude
    //    killed it); the tree becomes root's, in a root-only directory.
    let work = seal(&work, &run.join("sealed"))?;
    // 3. Check by rule.
    println!("== checking the change");
    let base = walk(Path::new(SRC))?;
    let changed = walk(&work)?;
    let change = check_change(name, &base, &changed)?;
    if let Some(login) = &login {
        let secrets = secrets_in(login);
        if change.files.values().any(|b| secrets.iter().any(|s| String::from_utf8_lossy(b).contains(s.as_str()))) {
            return Err("the generated code contains the Claude login; refused".into());
        }
    }
    println!("   pkgs/{}: {} files", name, change.files.len());
    // 4. Capability diff (a hint: the boundary is that it never runs as root).
    let caps = capabilities(&change);
    println!("== capabilities (as the code appears to use them)");
    if caps.is_empty() {
        println!("   + none: it only computes and prints");
    }
    for c in &caps {
        println!("   + {}: {}{}", c, describe(c), if p.needs.contains(c) { "" } else { "   << not declared" });
    }
    let undeclared: Vec<String> = caps.difference(&p.needs).cloned().collect();
    if !undeclared.is_empty() {
        return Err(format!("the code does more than PROMPT.md declares ({}); add them to needs: if that's intended", undeclared.join(", ")));
    }
    // 5. A second, separate review: pkgbuild again, read-only tools, root's
    //    copies of the prompt and the change, nothing else of pkgbuild's alive.
    println!("== review (a separate Claude session)");
    let rsandbox = run.join("review");
    fs::create_dir(&rsandbox).map_err(|e| e.to_string())?;
    let review = rsandbox.join("files");
    fs::create_dir(&review).map_err(|e| e.to_string())?;
    fs::write(review.join("PROMPT.md"), &p.text).map_err(|e| e.to_string())?;
    fs::write(review.join("CHANGE.txt"), change_listing(name, &change)).map_err(|e| e.to_string())?;
    for f in ["PROMPT.md", "CHANGE.txt"] {
        fs::set_permissions(review.join(f), fs::Permissions::from_mode(0o444)).map_err(|e| e.to_string())?;
    }
    fs::set_permissions(&review, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
    sandbox_home(&rsandbox.join("home"), login.as_deref(), REVIEW_UID)?;
    std::os::unix::fs::lchown(&rsandbox, Some(REVIEW_UID), Some(REVIEW_UID)).map_err(|e| e.to_string())?;
    fs::set_permissions(&rsandbox, fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
    let verdict = run_claude(REVIEW_UID, &reviewer_prompt(p, &caps), "Read,Glob,Grep", &review, &rsandbox.join("home"), &run.join("review.out"), REVIEW_SECS)?;
    let last: String = verdict.lines().rev().map(str::trim).find(|l| l.contains("VERDICT:")).unwrap_or("").trim_matches('`').chars().filter(|c| !c.is_control()).take(200).collect();
    println!("   {}", if last.is_empty() { "(no verdict)" } else { &last });
    if last != "VERDICT: APPROVE" {
        return Err(format!("the review didn't approve it: {}", if last.is_empty() { "no verdict" } else { &last }));
    }
    // The sandboxes are done: lift their process limit before gen runs.
    asta_sys::limit_processes(u64::MAX).map_err(|e| format!("process limit: {}", e))?;
    // 6. Into /src, then a generation. On any failure /src goes back to
    //    exactly the commit it was at.
    println!("== building a generation");
    let before = git(&["rev-parse", "HEAD"])?.trim().to_string();
    let dir = format!("{}/pkgs/{}", SRC, name);
    let apply = || -> R<()> {
        for (f, bytes) in &change.files {
            let path = Path::new(&dir).join(f);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            fs::write(&path, bytes).map_err(|e| format!("{}: {}", path.display(), e))?;
        }
        fs::write(format!("{}/pkgs/Cargo.toml", SRC), pkgs_manifest()?).map_err(|e| e.to_string())?;
        let mut spec = fs::read_to_string(format!("{}/system.spec", SRC)).map_err(|e| e.to_string())?;
        if !spec.ends_with('\n') {
            spec.push('\n');
        }
        spec.push_str(&format!("package {} {}\n", name, change.binary));
        fs::write(format!("{}/system.spec", SRC), spec).map_err(|e| e.to_string())
    };
    let title = p.text.lines().find_map(|l| l.strip_prefix("# ")).unwrap_or(name).chars().filter(|c| !c.is_control()).take(80).collect::<String>();
    let built = apply().and_then(|()| gen(&["build", "--package", "-m", &format!("asta-pkg install {}: {}", name, title)]));
    if let Err(e) = built {
        let _ = git(&["reset", "-q", "--hard", &before]);
        let _ = fs::remove_dir_all(&dir);
        return Err(e);
    }
    let record = format!("{}/{}", INSTALLED, name);
    fs::create_dir_all(&record).map_err(|e| e.to_string())?;
    fs::write(format!("{}/PROMPT.md", record), &p.text).map_err(|e| e.to_string())?;
    fs::write(format!("{}/capabilities", record), caps.iter().cloned().collect::<Vec<_>>().join("\n")).map_err(|e| e.to_string())?;
    fs::write(format!("{}/binary", record), &change.binary).map_err(|e| e.to_string())?;
    gen(&["switch"])?;
    println!("== {} installed as /current/bin/{} (runs as pkgapp, never root; on probation like any change)", name, change.binary);
    Ok(())
}

/// /current/bin/NAME for a prompt package: run the real program,
/// /current/pkg/NAME, never as root. Only returns on failure.
fn run_package(me: &str) -> String {
    if !valid_name(me) {
        return "not a package name".into();
    }
    let real = format!("/current/pkg/{}", me);
    let target = match fs::canonicalize(&real) {
        Ok(t) if t.starts_with("/persist/store/") => t,
        Ok(t) => return format!("{} points outside the store ({})", real, t.display()),
        Err(e) => return format!("{}: {} (not an installed prompt package)", real, e),
    };
    let mut cmd = Command::new(&target);
    cmd.args(std::env::args().skip(1));
    let uid = fs::metadata("/proc/self").map(|m| m.uid()).unwrap_or(u32::MAX);
    if uid != 0 && uid != APP_UID {
        // Running it as yourself would give it your files (and, for the
        // claude user, Claude's login): prompt packages run only as pkgapp.
        return "prompt packages run as pkgapp: start them as root (they switch users), e.g. from the root shell".into();
    }
    if uid == 0 {
        // As root: become pkgapp, with its own home and a plain environment.
        let prepared = (|| -> R<()> {
            match fs::symlink_metadata(APP_HOME) {
                Ok(m) if m.is_dir() && m.uid() == APP_UID => {}
                Ok(_) => return Err(format!("{} isn't pkgapp's directory", APP_HOME)),
                Err(_) => {
                    fs::create_dir_all(PKG).map_err(|e| e.to_string())?;
                    fs::create_dir(APP_HOME).map_err(|e| e.to_string())?;
                    std::os::unix::fs::lchown(APP_HOME, Some(APP_UID), Some(APP_UID)).map_err(|e| e.to_string())?;
                    fs::set_permissions(APP_HOME, fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
                }
            }
            asta_sys::drop_privileges(APP_UID, APP_UID).map_err(|e| format!("can't become pkgapp: {}", e))?;
            asta_sys::set_no_new_privs().map_err(|e| e.to_string())
        })();
        if let Err(e) = prepared {
            return e;
        }
        if let Err(e) = asta_sys::cloexec_from(3) {
            return e.to_string();
        }
        cmd.env_clear().env("HOME", APP_HOME).env("PATH", "/current/bin:/usr/bin").current_dir(APP_HOME);
        for var in ["TERM", "LANG", "WAYLAND_DISPLAY", "XDG_RUNTIME_DIR", "HTTPS_PROXY", "https_proxy", "ASTA_APP_STATE", "COLUMNS", "LINES"] {
            if let Ok(v) = std::env::var(var) {
                cmd.env(var, v);
            }
        }
    }
    format!("{}: {}", target.display(), cmd.exec())
}

fn list() -> R<()> {
    let mut names: Vec<String> = fs::read_dir(INSTALLED).map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default();
    names.sort();
    if names.is_empty() {
        println!("no prompt packages (asta-pkg install PROMPT.md)");
    }
    for n in names {
        let caps = fs::read_to_string(format!("{}/{}/capabilities", INSTALLED, n)).unwrap_or_default();
        let caps: Vec<&str> = caps.lines().collect();
        let gone = if fs::metadata(format!("{}/pkgs/{}", SRC, n)).is_err() { "  (not in /src: rolled back?)" } else { "" };
        println!("{:<20} {}{}", n, if caps.is_empty() { "-".to_string() } else { caps.join(", ") }, gone);
    }
    Ok(())
}

fn show(name: &str) -> R<()> {
    if !valid_name(name) {
        return Err(format!("{:?} isn't a package name", name));
    }
    let dir = format!("{}/{}", INSTALLED, name);
    let prompt = fs::read_to_string(format!("{}/PROMPT.md", dir)).map_err(|_e| format!("no package {}", name))?;
    println!("{}\n\ncapabilities: {}", prompt.trim(), fs::read_to_string(format!("{}/capabilities", dir)).unwrap_or_default().lines().collect::<Vec<_>>().join(", "));
    Ok(())
}

fn remove(name: &str) -> R<()> {
    need_root()?;
    if !valid_name(name) {
        return Err(format!("{:?} isn't a package name", name));
    }
    let record = format!("{}/{}", INSTALLED, name);
    let binary = fs::read_to_string(format!("{}/binary", record)).map_err(|_e| format!("no package {}", name))?.trim().to_string();
    if !git(&["status", "--porcelain"])?.trim().is_empty() {
        return Err("/src has uncommitted changes; build or set them aside first".into());
    }
    let before = git(&["rev-parse", "HEAD"])?.trim().to_string();
    let spec = fs::read_to_string(format!("{}/system.spec", SRC)).map_err(|e| e.to_string())?;
    let line = format!("package {} {}", name, binary);
    let spec: String = spec.lines().filter(|l| l.split_whitespace().collect::<Vec<_>>().join(" ") != line).map(|l| format!("{}\n", l)).collect();
    fs::write(format!("{}/system.spec", SRC), spec).map_err(|e| e.to_string())?;
    fs::remove_dir_all(format!("{}/pkgs/{}", SRC, name)).map_err(|e| e.to_string())?;
    fs::write(format!("{}/pkgs/Cargo.toml", SRC), pkgs_manifest()?).map_err(|e| e.to_string())?;
    if let Err(e) = gen(&["build", "-m", &format!("asta-pkg remove {}", name)]) {
        let _ = git(&["reset", "-q", "--hard", &before]);
        return Err(e);
    }
    fs::remove_dir_all(&record).map_err(|e| e.to_string())?;
    gen(&["switch"])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_header_and_heading() -> R<()> {
        let p = parse_prompt("---\nname: stop-watch\nneeds: gui, files\n---\n# Whatever\nA stopwatch.\n")?;
        if p.name != "stop-watch" || p.needs.len() != 2 {
            return Err("header not read".into());
        }
        let p = parse_prompt("# Tip Calculator!\nSplits bills.")?;
        if p.name != "tip-calculator" || !p.needs.is_empty() {
            return Err(format!("heading gave {}", p.name));
        }
        if parse_prompt("---\nneeds: root\n---\n# x y").is_ok() || parse_prompt("no heading").is_ok() {
            return Err("bad prompts accepted".into());
        }
        Ok(())
    }

    #[test]
    fn manifests() -> R<()> {
        let good = "[package]\nname = \"tip\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[[bin]]\nname = \"tip\"\npath = \"src/main.rs\"\n\n[dependencies]\ngui = { path = \"../../gui\" }\n\n[lints]\nworkspace = true\n";
        if check_manifest("tip", good)? != "tip" {
            return Err("binary name".into());
        }
        for bad in [
            good.replace("[lints]\nworkspace = true\n", ""),
            good.replace("edition = \"2021\"", "build = \"build.rs\""),
            good.replace("gui = { path = \"../../gui\" }", "serde = \"1\""),
            good.replace("gui = { path = \"../../gui\" }", "gui = { path = \"../../../etc\" }"),
            format!("{}[build-dependencies]\n", good),
            good.replace("name = \"tip\"\npath", "name = \"asta-probe\"\npath"),
            format!("{}[[bin]]\nname = \"asta-probe\"\n", good),
        ] {
            if check_manifest("tip", &bad).is_ok() {
                return Err(format!("accepted: {}", bad));
            }
        }
        Ok(())
    }

    #[test]
    fn rust_rules() -> R<()> {
        let head = "#![forbid(unsafe_code)]\n";
        if check_rust("a.rs", &format!("{}fn main() {{ println!(\"hi {{}}\", std::env::args().count()); }}", head)).is_err() {
            return Err("plain code refused".into());
        }
        for bad in [
            "unsafe { }",
            "include_bytes!(\"/etc/shadow\")",
            "include_str !(\"/etc/shadow\")",
            "macro_rules! m { ($i:ident) => { $i!(\"/x\") } } m!(include_bytes)",
            "use std::include_bytes as ib;",
            "#[path = \"/x\"] mod m;",
            "# [ path = \"/x\" ] mod m;",
            "#[cfg_attr(all(), path = \"/home/claude/x.rs\")] mod x;",
            "#[cfg_attr(all(), no_mangle)] fn f() {}",
            "#[ link_section = \".x\"] static S: u8 = 0;",
            "std::arch::asm!(\"\")",
            "fn f() { let _ = env!(\"HOME\"); }",
            "#![no_std]",
            "#/**/[path = \"../README.md\"] mod readme;",
            "#// hidden\n[path = \"../README.md\"] mod readme;",
            "#\u{200E}[path = \"x\"] mod m;",
            "#[debugger_visualizer(gdb_script_file = \"/etc/shadow\")] mod m {}",
            "fn f() { let s = \"//\"; } #[path = \"x\"] mod m;",
            "fn f() { let c = '\"'; } #[path = \"x\"] mod m;",
            "fn f() { let s = r#\"x\"#; } #[link_section = \".x\"] static S: u8 = 0;",
            "fn f() { let _a = cr\"\\\"; let s = include_str!(\"/x\"); // \"\n}",
            "fn f() { stringify!('\\''\"'\"); include_str!(\"/x\"); // \"\n}",
            "fn f() { stringify!('r\"\\\"\"); include_str!(\"/x\"); // \"\n}",
            "fn f() { let _ = b'\\''; }",
            "#[test] fn t() {}",
            "#\x0b[path = \"notes.txt\"] mod notes;",
            "fn f() { let _ = env\x0b!(\"HOME\"); }",
        ] {
            if check_rust("a.rs", &format!("{}{}", head, bad)).is_ok() {
                return Err(format!("accepted {}", bad));
            }
        }
        // Ordinary code passes: derives, lifetimes, chars, strings and
        // comments that mention banned words.
        let fine = "#![forbid(unsafe_code)]\n/// Doesn't include anything unsafe.\n#[derive(Debug, Clone)]\nstruct S<'a> { s: &'a str }\nfn f<'a>(x: &'a str) -> char { let _ = \"include unsafe #[path] \\\" still a string\"; let _ = '\\''; let _ = '\"'; let _ = '\\u{1F600}'; 'outer: loop { break 'outer; } x.chars().next().unwrap_or('x') }\n";
        check_rust("ok.rs", fine)?;
        // The forbid line must come first, as code.
        if check_rust("a.rs", "// #![forbid(unsafe_code)]\nfn main() {}").is_ok() || check_rust("a.rs", "fn main() {}\n#![forbid(unsafe_code)]").is_ok() {
            return Err("forbid line not first".into());
        }
        if check_app_file("build.rs", b"").is_ok() || check_app_file("src/../x.rs", b"").is_ok() || check_app_file(".cargo/config.toml", b"").is_ok() || check_app_file("src/bin/asta-probe.rs", b"").is_ok() {
            return Err("bad paths accepted".into());
        }
        Ok(())
    }

    #[test]
    fn sandbox_login_has_no_refresh_token() -> R<()> {
        let later = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_err(|e| e.to_string())?.as_millis().saturating_add(3_600_000);
        let login = format!("{{\"claudeAiOauth\":{{\"accessToken\":\"sk-ant-oat01-aaaaaaaaaaaaaaaaaaaa\",\"refreshToken\":\"sk-ant-ort01-bbbbbbbbbbbbbbbbbbbb\",\"expiresAt\":{},\"scopes\":[\"user:inference\"]}}}}", later);
        let out = String::from_utf8(sandbox_login(login.as_bytes())?).map_err(|e| e.to_string())?;
        if out.contains("refreshToken") || out.contains("ort01") || !out.contains("oat01") || !out.contains("scopes") {
            return Err(out);
        }
        let stale = login.replace(&later.to_string(), "1000");
        if sandbox_login(stale.as_bytes()).is_ok() {
            return Err("an expiring token was accepted".into());
        }
        Ok(())
    }

    #[test]
    fn change_rules() -> R<()> {
        let tmp = std::env::temp_dir().join(format!("asta-pkg-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let (base, work) = (tmp.join("base"), tmp.join("work"));
        let w = |root: &Path, f: &str, s: &str| -> R<()> {
            let p = root.join(f);
            fs::create_dir_all(p.parent().ok_or("no parent")?).map_err(|e| e.to_string())?;
            fs::write(p, s).map_err(|e| e.to_string())
        };
        for root in [&base, &work] {
            w(root, "Cargo.toml", "[workspace]\nmembers = [\"gui\", \"apps/calc\"]\n")?;
            w(root, "system.spec", "component calc calc asta-calc\n")?;
            w(root, "gui/src/lib.rs", "")?;
        }
        w(&work, "pkgs/tip/Cargo.toml", "[package]\nname = \"tip\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ngui = { path = \"../../gui\" }\n[lints]\nworkspace = true\n")?;
        w(&work, "pkgs/tip/src/main.rs", "#![forbid(unsafe_code)]\nfn main() { let _ = std::fs::read(\"x\"); }\n")?;
        let c = check_change("tip", &walk(&base)?, &walk(&work)?)?;
        let caps = capabilities(&c);
        let ok = c.binary == "tip" && caps.contains("gui") && caps.contains("files") && !caps.contains("network");
        // Touching anything else, the spec and workspace included, is refused.
        let mut refused = true;
        for (f, s) in [("gui/src/lib.rs", "pub fn evil() {}"), ("system.spec", "component calc calc asta-calc\npackage tip tip\n"), ("Cargo.toml", "[workspace]\nmembers = [\"gui\", \"apps/calc\", \"pkgs/tip\"]\n")] {
            let before = fs::read_to_string(work.join(f)).map_err(|e| e.to_string())?;
            w(&work, f, s)?;
            refused &= check_change("tip", &walk(&base)?, &walk(&work)?).is_err();
            w(&work, f, &before)?;
        }
        w(&work, "apps/tip/src/main.rs", "#![forbid(unsafe_code)]\nfn main() {}\n")?;
        refused &= check_change("tip", &walk(&base)?, &walk(&work)?).is_err();
        let _ = fs::remove_dir_all(&tmp);
        if !ok || !refused {
            return Err(format!("ok {} refused {}", ok, refused));
        }
        Ok(())
    }
}
